/*
 * xwa-tool's dual bootloader for the Xteink X4 (ESP32-C3) and X4 Pro
 * (ESP32-S3).
 *
 * ESP-IDF's second-stage bootloader with its start replaced: it reads a
 * button once as the reader starts. Up, it boots the app slot the OTA data
 * selects, as ESP-IDF's own bootloader would. Held, it boots the other
 * slot and makes the OTA data select it, so that firmware starts from then
 * on, until the button is held again; each firmware finds itself the
 * running OTA slot.
 *
 * On the X4 the face buttons are read the way the X4 Dualbooter's
 * bootloader reads them (lowio.xyz, "x4boot"), worked out from that binary,
 * with the same thresholds; see docs/dual-boot.md. x4boot boots the first
 * slot unless a button is held; this one switches instead. The X4 Pro has
 * no face-button ladder: its Right key, a plain GPIO, is read instead,
 * with the same timing.
 */
#include <stdbool.h>
#include <string.h>
#include "sdkconfig.h"
#include "esp_log.h"
#include "esp_rom_sys.h"
#include "esp_flash_partitions.h"
#include "bootloader_init.h"
#include "bootloader_utility.h"
#include "bootloader_common.h"
#include "bootloader_flash_priv.h"
#include "esp_image_format.h"
#if CONFIG_IDF_TARGET_ESP32C3
#include "hal/adc_ll.h"
#include "soc/system_struct.h"
#elif CONFIG_IDF_TARGET_ESP32S3
#include "hal/gpio_ll.h"
#include "soc/io_mux_reg.h"
#else
#error "xwa-tool's dual bootloader is for the X4 (ESP32-C3) and X4 Pro (ESP32-S3)"
#endif

static const char *TAG = "xwa-boot";

/*
 * Kept in the image, where tools and firmware look for them in the first
 * 32 KB of the flash:
 * - "xwa-dualboot:1": this bootloader, for xwa-tool.
 * - "paperpaw-dualboot:1": "I manage the two slots; never write the other
 *   one, nor the OTA data" (PaperPaw's convention, docs/dual-boot.md there).
 */
__attribute__((used)) static const char MARKERS[] = "xwa-dualboot:1\0paperpaw-dualboot:1";

#define SAMPLES 20
#define SAMPLE_GAP_US 2000
/* Time for the button to settle (and be pressed) after power-on. */
#define SETTLE_US 200000

#if CONFIG_IDF_TARGET_ESP32C3

/* The face buttons: a resistor ladder on GPIO1, ADC1 channel 1. */
#define FACE_CHANNEL ADC_CHANNEL_1
/* A sample this low is a button down; the median must be lower still. */
#define DOWN_SAMPLE 3800
#define DOWN_MEDIAN 3700
/* Too few good samples to tell: up. */
#define MIN_SAMPLES 15

/*
 * One reading of ADC1 in one-shot mode: done is polled every 2 us, for at
 * most 2 ms (-1 then), and the result read 20 us after it.
 */
static int read_once(void)
{
    adc_oneshot_ll_start(false);
    adc_oneshot_ll_clear_event(ADC_LL_EVENT_ADC1_ONESHOT_DONE);
    esp_rom_delay_us(2);
    adc_oneshot_ll_start(true);
    for (int tries = 1000; tries > 0; tries--) {
        if (adc_oneshot_ll_get_event(ADC_LL_EVENT_ADC1_ONESHOT_DONE)) {
            esp_rom_delay_us(20);
            int raw = (int)adc_oneshot_ll_get_raw_result(ADC_UNIT_1);
            adc_oneshot_ll_clear_event(ADC_LL_EVENT_ADC1_ONESHOT_DONE);
            adc_oneshot_ll_start(false);
            return raw;
        }
        esp_rom_delay_us(2);
    }
    adc_oneshot_ll_start(false);
    return -1;
}

/*
 * Whether a face button is held: after 200 ms to settle, 20 samples 2 ms
 * apart (about a quarter of a second in all); held when their
 * median is under 3700 and three quarters of them are under 3800. `raw`
 * gets the median (-1 when too few samples were read).
 */
static bool button_held(int *raw)
{
    bool clock_was_on = SYSTEM.perip_clk_en0.reg_apb_saradc_clk_en;
    SYSTEM.perip_clk_en0.reg_apb_saradc_clk_en = 1;
    SYSTEM.perip_rst_en0.reg_apb_saradc_rst = 1;
    SYSTEM.perip_rst_en0.reg_apb_saradc_rst = 0;
    adc_ll_digi_set_power_manage(ADC_LL_POWER_SW_ON);
    adc_oneshot_ll_disable_all_unit();
    adc_oneshot_ll_enable(ADC_UNIT_1);
    adc_oneshot_ll_set_atten(ADC_UNIT_1, FACE_CHANNEL, ADC_ATTEN_DB_12);
    adc_oneshot_ll_set_channel(ADC_UNIT_1, FACE_CHANNEL);
    esp_rom_delay_us(SETTLE_US);

    for (int i = 0; i < 4; i++) {
        read_once(); // settling
    }
    uint16_t samples[SAMPLES];
    int n = 0;
    int down = 0;
    for (int i = 0; i < SAMPLES; i++) {
        int v = read_once();
        if (v >= 0) {
            samples[n++] = (uint16_t)v;
            down += v < DOWN_SAMPLE;
        }
        esp_rom_delay_us(SAMPLE_GAP_US);
    }

    // Leave the ADC as the firmware expects to find it.
    adc_oneshot_ll_start(false);
    adc_oneshot_ll_disable_all_unit();
    adc_oneshot_ll_clear_event(ADC_LL_EVENT_ADC1_ONESHOT_DONE);
    adc_ll_digi_set_power_manage(ADC_LL_POWER_SW_OFF);
    esp_rom_delay_us(10);
    SYSTEM.perip_rst_en0.reg_apb_saradc_rst = 1;
    SYSTEM.perip_rst_en0.reg_apb_saradc_rst = 0;
    esp_rom_delay_us(10);
    adc_ll_digi_set_power_manage(ADC_LL_POWER_BY_FSM);
    adc_oneshot_ll_disable_all_unit();
    SYSTEM.perip_clk_en0.reg_apb_saradc_clk_en = clock_was_on;

    if (n < MIN_SAMPLES) {
        *raw = -1;
        return false;
    }
    for (int i = 1; i < n; i++) { // insertion sort
        uint16_t v = samples[i];
        int j = i - 1;
        while (j >= 0 && samples[j] > v) {
            samples[j + 1] = samples[j];
            j--;
        }
        samples[j + 1] = v;
    }
    int median = n % 2 ? samples[n / 2] : (samples[n / 2 - 1] + samples[n / 2]) / 2;
    *raw = median;
    return median < DOWN_MEDIAN && 4 * down >= 3 * n;
}

#define BUTTON "face"

#elif CONFIG_IDF_TARGET_ESP32S3

/*
 * The X4 Pro's Right key (next page): GPIO7, active low with the pad's
 * pull-up. Not the Left key: GPIO0 is a strapping pin, and held at power-on
 * it starts the chip's download mode instead of this bootloader.
 */
#define RIGHT_GPIO 7

/*
 * Whether the Right key is held: after 200 ms to settle, 20 samples 2 ms
 * apart, held when three quarters of them are low. `raw` gets how many were.
 * The pad is left as it was found.
 */
static bool button_held(int *raw)
{
    uint32_t pad = REG_READ(IO_MUX_GPIO7_REG);
    gpio_ll_func_sel(&GPIO, RIGHT_GPIO, PIN_FUNC_GPIO);
    gpio_ll_pulldown_dis(&GPIO, RIGHT_GPIO);
    gpio_ll_pullup_en(&GPIO, RIGHT_GPIO);
    gpio_ll_input_enable(&GPIO, RIGHT_GPIO);
    esp_rom_delay_us(SETTLE_US);

    int down = 0;
    for (int i = 0; i < SAMPLES; i++) {
        down += gpio_ll_get_level(&GPIO, RIGHT_GPIO) == 0;
        esp_rom_delay_us(SAMPLE_GAP_US);
    }
    REG_WRITE(IO_MUX_GPIO7_REG, pad);
    *raw = down;
    return 4 * down >= 3 * SAMPLES;
}

#define BUTTON "right"

#endif

/* Whether a slot starts with an app image's header. */
static bool has_image(const esp_partition_pos_t *slot)
{
    esp_image_header_t header;
    if (bootloader_flash_read(slot->offset, &header, sizeof(header), true) != ESP_OK) {
        return false;
    }
    return header.magic == ESP_IMAGE_HEADER_MAGIC && header.segment_count >= 1
        && header.segment_count <= 16;
}

/*
 * Makes the OTA data select `slot`, as ESP-IDF would after updating to it:
 * a new entry in the sector not holding the active one, with the next
 * sequence number that selects the slot, marked valid. Nothing is written
 * when it already selects the slot.
 */
static void select_in_otadata(const bootloader_state_t *bs, int slot)
{
    esp_ota_select_entry_t two[2];
    if (bootloader_common_read_otadata(&bs->ota_info, two) != ESP_OK) {
        return;
    }
    bool valid[2] = {
        bootloader_common_ota_select_valid(&two[0]),
        bootloader_common_ota_select_valid(&two[1]),
    };
    int active = -1;
    if (valid[0] && valid[1]) {
        active = two[0].ota_seq >= two[1].ota_seq ? 0 : 1;
    } else if (valid[0] || valid[1]) {
        active = valid[0] ? 0 : 1;
    }
    uint32_t count = bs->app_count;
    uint32_t seq = active < 0 ? 0 : two[active].ota_seq;
    int was = active < 0 ? -1 : (int)((seq - 1) % count);
    if (was == slot) {
        return;
    }
    if (seq >= UINT32_MAX - count) {
        ESP_LOGW(TAG, "otadata seq unusable, left alone");
        return;
    }
    // The smallest seq above the active one with (seq - 1) % count == slot.
    uint32_t next = seq + 1 + ((uint32_t)slot + count - seq % count) % count;
    int sector = active == 0 ? 1 : 0;
    esp_ota_select_entry_t entry;
    memset(&entry, 0xFF, sizeof(entry));
    entry.ota_seq = next;
    entry.ota_state = ESP_OTA_IMG_VALID;
    entry.crc = bootloader_common_ota_select_crc(&entry);

    uint32_t at = bs->ota_info.offset + (uint32_t)sector * SPI_FLASH_SEC_SIZE;
    esp_err_t err = bootloader_flash_erase_sector(at / SPI_FLASH_SEC_SIZE);
    if (err == ESP_OK) {
        err = bootloader_flash_write(at, &entry, sizeof(entry), false);
    }
    if (err != ESP_OK) {
        ESP_LOGE(TAG, "otadata write failed (0x%x)", err);
        return;
    }
    esp_ota_select_entry_t back;
    bool ok = bootloader_flash_read(at, &back, sizeof(back), false) == ESP_OK
        && back.ota_seq == next && bootloader_common_ota_select_valid(&back);
    ESP_LOGI(TAG, "otadata[%d] <- seq %u (slot %d, was %d) %s", sector, (unsigned)next, slot, was,
             ok ? "ok" : "VERIFY FAILED");
}

void __attribute__((noreturn)) call_start_cpu0(void)
{
    // Keeps the markers in the image, which nothing else refers to.
    __asm__ volatile("" ::"r"(MARKERS));
    if (bootloader_init() != ESP_OK) {
        bootloader_reset();
    }
    bootloader_state_t bs = {0};
    if (!bootloader_utility_load_partition_table(&bs)) {
        ESP_LOGE(TAG, "load partition table error!");
        bootloader_reset();
    }

    // The slot ESP-IDF's bootloader would boot: the OTA data's, else the
    // first.
    int current = bootloader_utility_get_selected_boot_partition(&bs);
    if (current == INVALID_INDEX) {
        bootloader_reset();
    }
    int raw;
    bool held = button_held(&raw);
    int slot = current;
    if (held && bs.app_count >= 2 && bs.ota_info.offset != 0
        && bs.ota_info.size >= 2 * SPI_FLASH_SEC_SIZE) {
        int other = current == 1 ? 0 : 1;
        if (has_image(&bs.ota[other])) {
            select_in_otadata(&bs, other);
            slot = other;
        } else {
            ESP_LOGW(TAG, "slot %d has no image header, staying", other);
        }
    }
    ESP_LOGI(TAG, BUTTON " %s raw %d, slot %d", held ? "down" : "up", raw, slot);

    // Boots the slot; ESP-IDF falls back to another if it will not start.
    bootloader_utility_load_boot_image(&bs, slot);
}

#if CONFIG_LIBC_NEWLIB
// Return global reent struct if any newlib functions are linked to bootloader
struct _reent *__getreent(void)
{
    return _GLOBAL_REENT;
}
#endif
