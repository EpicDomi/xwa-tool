# Wikis from their own sites

The Kiwix library has Wikipedia and its sister projects, but not the wikis
fans keep: Fandom's, and many on sites of their own. xwa-tool downloads those
itself (`crates/xwa-wiki`; **Get Wikis › Fan wikis** in the app,
`xwa-tool download-wiki` on the command line) and writes a ZIM file, which it
then converts like any other. Kiwix's own apps open it too.

It works for any wiki that runs [MediaWiki](https://www.mediawiki.org), the
software of Wikipedia and Fandom, and lets programs read it.

## What it asks of a site

Everything comes through MediaWiki's API (`api.php`), which is there for
programs.

- **It says who it is.** Its `User-Agent` is xwa-tool's name, version and
  address. It never passes for a browser.
- **One page at a time.** The next page is asked for when the one before has
  come, as MediaWiki's [etiquette](https://www.mediawiki.org/wiki/API:Etiquette)
  asks. Pictures come alongside, from a server made for them (Fandom's, a CDN)
  at eight a second at most, or two at a time from the wiki's own.
- **It waits when told to**: after a "too many requests" or a server error,
  for as long as the server says, and when the wiki's databases are behind
  (`maxlag`).
- **It keeps to `robots.txt`**: a site that asks programs not to use its API
  is not downloaded, and a `Crawl-delay` is kept.
- **It takes no for an answer.** A site that answers with "forbidden", or a
  test for people, is left alone. A picture server that starts to refuse
  partway has likely had too many requests at once: it is left alone for a
  minute, then asked for one picture a second, and not at all if it still
  refuses. The text goes on without it, and the pictures it withheld can be
  got another day; nothing else is downloaded again.

What a site's terms of use say about copies made by programs is between it
and whoever makes one. The licence its writers chose is shown before a
download, and goes into the ZIM, every page of it, and the archive. Pictures
can be under other terms than the text.

## How it goes

1. **Finding the wiki.** From the address given, or that of any page in the
   wiki, it tries the places the API usually is. A name without an address is
   one of Fandom's. The wiki's own description gives its name, language,
   licence and size.
2. **Listing.** Every page in its article namespaces, with the number of its
   last change, and every redirect with where it leads: a request for each
   500.
3. **Pages** (`action=parse`): the HTML of each, as the wiki renders it, with
   its templates filled in. Fandom's database dumps have only the source,
   which nothing but the wiki can turn into pages.
4. **Pictures**, each once: from Fandom's server at up to 800 pixels wide, the
   most an archive keeps; elsewhere at the largest size the page itself
   names, so that the wiki makes none for us.
5. **The ZIM**: links lead to the pages in the file, and those to pages it
   lacks (categories, files, pages not written yet) become text. Scripts,
   styles, forms and players are left out. All other markup is kept, and it
   is the converter that makes sense of it, so what it learns later needs no
   new download.

What has come is kept in a `.part` file, record by record, each with a
checksum. A download that was paused, or cut off by a crash, carries on from
the last whole record, asking only for pages it lacks and those changed
since.

A page or picture the wiki cannot give is left out and counted. If more than
one page in fifty fails, the download stops, to be tried again.

## What the converter does with Fandom's pages

Fandom's pages are from MediaWiki's older parser, with extensions of its own:

| On the page | In the archive |
|---|---|
| Portable infoboxes, with their groups and side-by-side rows | The article's infobox. Further ones are tables where they stand |
| Several pictures behind tabs in an infobox | The one the page opens with |
| Galleries | Galleries, with their captions |
| Tabs in the text | Each tab's name in bold, then what is behind it |
| "Quick Answers", questions and answers made by a program | Left out |
| Small pictures without a caption (emblems in notices) | Left out |
| Tables of one row that only place things side by side | Text |

## Measured

The Dune Wiki (`dune.fandom.com`), downloaded whole on 22 December 2026:

| | |
|---|---|
| Listed by the wiki | 5,176 articles, 7,042 pictures (not all of them in articles) |
| In the ZIM | 5,174 pages, 1,414 redirects, 6,318 pictures; none failed |
| Download | 30 minutes, 0.35 s a page |
| ZIM | 434 MB (454 MB estimated) |
| Archive for the X4 Pro | 221 MB, of which text 3.4 MB; made in 55 seconds |
| Archive for the X4 | 222 MB |
| Links between articles | 101,310 |

The app's estimates come from these: 6 KB a page, 60 KB for each picture the
wiki has, and 0.45 s a page, which leaves some room for slower lines.

libzim, the library Kiwix's apps read ZIM files with, passes the file in its
integrity check, and finds its pages by title.
