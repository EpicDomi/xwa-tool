cmake_minimum_required(VERSION 3.16)
# The reader to build for: x4 (the default) or x4pro.
if(NOT DEFINED XWA_READER)
    set(XWA_READER x4)
endif()
set(SDKCONFIG_DEFAULTS
    "${CMAKE_CURRENT_LIST_DIR}/../sdkconfig.defaults"
    "${CMAKE_CURRENT_LIST_DIR}/../${XWA_READER}.defaults")
include($ENV{IDF_PATH}/tools/cmake/project.cmake)
idf_build_set_property(MINIMAL_BUILD ON)
project(xwa-dualboot)
