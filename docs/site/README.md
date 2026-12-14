# Building the ansi documentation

From the repository root, with Python 3.12, build the static site and serve
it at [localhost:8765/ansi/](http://localhost:8765/ansi/). The build uses
Playwright with `google-chrome` or `chromium` on PATH to render social cards.

```sh
python3 -m venv target/docs-env
. target/docs-env/bin/activate
python -m pip install -r docs/site/requirements.txt
# If neither browser is on PATH, run python -m playwright install chromium
python docs/site/build.py
python -m http.server 8765 --bind 127.0.0.1 --directory target/pages
```

The build writes `target/pages/ansi/`. Only that directory is published.
Navigation links are relative. Each public HTML page gets an absolute
canonical URL under `https://rlouf.github.io/ansi/`. The build writes the
same URLs to `sitemap.xml`. Search runs in the browser over the rendered text.

## Editing the site

- Edit [home.html](home.html) for the documentation directory.
- Edit [book.md](../book.md) for the book. Use `##` for a part, `###` for a
  chapter and `####` for a heading within a chapter. Follow a fenced listing
  with a paragraph in italics for its caption. The build numbers listings and
  chapters and generates both the continuous edition and individual pages.
  Chapter headings determine the page URLs and the continuous book’s anchors.
- Edit the original Markdown guides for the reference. The `GUIDES` mapping
  in [build.py](build.py) sets the order, sidebar labels and link prefixes.
  The build translates links between included documents to local anchors.
  Other repository links go to GitHub.
- The SVGs come from [docs/logo](../logo/README.md). Layout, syntax colors,
  mobile and print styles live in [style.css](style.css).

## Sharing a chapter

Use **Chapter link** beside a chapter heading to share its own page, such
as `/ansi/book/close-the-terminal/`. The continuous book keeps its original
`/ansi/book/#close-the-terminal` links for reading and printing. Social
crawlers only receive the part before `#`, so those links show the book cover.

The build renders [card.html](card.html) with the ansi wordmark and writes
a 1200 × 630 `card.png` next to each `index.html`. The HTML includes Open
Graph and X card tags with absolute image URLs. To preview a card locally,
open [an example PNG](http://localhost:8765/ansi/book/close-the-terminal/card.png).
Edit [chapters.toml](chapters.toml) to customize the text that accompanies a
chapter preview. New chapters use their opening paragraph by default.

## Running the checks

After building, run the checks in the same environment. The test starts
its own local server.

```sh
python docs/site/test_site.py
```

The checks cover the project URL prefix, internal links and fragments,
chapter navigation, Python syntax, mobile and desktop widths, command and
field searches, and browsing without JavaScript. They verify the social
metadata, PNG dimensions and distinct cards, then compare the sitemap and
canonical links with the expected public routes. Chapter routes are discovered
automatically. When adding a top-level page, include it in the build and
update `ROUTES` in [check_indexing.py](check_indexing.py).
Leave out fragment links, duplicate exports and preview URLs.

## Publishing

In [Settings → Pages](https://github.com/rlouf/ansi/settings/pages), set
**Build and deployment → Source** to **GitHub Actions** once. The
[Documentation workflow](../../.github/workflows/pages.yml) builds and checks
documentation changes on pull requests. A successful build on `main` deploys
to [rlouf.github.io/ansi/](https://rlouf.github.io/ansi/). To publish again
without changing a file, run **Actions → Documentation → Run workflow** on
`main`. Only the deployment job has permission to write Pages.

## Check the live site

After Pages deploys, run `python3 docs/site/check_indexing.py` from the
repository root. It requests the HTML and sitemap with Googlebot, Bingbot,
OAI-SearchBot and Claude-SearchBot user agents. This checks public access
from your network. Only the search providers can confirm indexing.

The host's [robots.txt](https://rlouf.github.io/robots.txt) governs all
project paths. A 404 there means no rules were published. A file under
`/ansi/` cannot change those rules. Keep search access separate from
training preferences.

Once the live check passes, submit [sitemap.xml](https://rlouf.github.io/ansi/sitemap.xml)
in [Google Search Console](https://search.google.com/search-console) and
[Bing Webmaster Tools](https://www.bing.com/webmasters/). Use a verified
property covering `https://rlouf.github.io/ansi/`. Record the submission
status and date in the tracking issue. After discovery, use URL Inspection
in both services to check the homepage, book and reference. Record any
indexing errors and unexpected canonical selections.
