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
Navigation links are relative. Each indexable HTML page gets an absolute
canonical URL under `https://rlouf.github.io/ansi/`. The build writes the
same URLs to `sitemap.xml`. Search runs in the browser over the rendered text.

## Editing the site

- Edit [home.html](home.html) for the documentation directory. The builder
  uses its heading and lead paragraph for the social card. The same lead
  supplies the page description, software metadata and `llms.txt` summary.
- Edit the [task guides](../guides/) and the `TASKS` mapping in [build.py](build.py).
  The filename determines the stable URL. Start with a question as the sole
  `#` heading, answer it directly and use `##` for the steps. The short titles
  and descriptions appear on the homepage, in the reference search and on cards.
- Edit [book.md](../book.md) for the book. Use `##` for a part, `###` for a
  chapter and `####` for a heading within a chapter. Follow a fenced listing
  with a paragraph in italics for its caption. The build numbers listings and
  chapters. The chapter heading determines its public URL and fragment.
  Preserve published slugs when editing the book.
- Edit the original Markdown guides for the reference. The `GUIDES` mapping
  in [build.py](build.py) sets the order, sidebar labels, descriptions and
  stable URL keys. Keep the key when moving a source file. Links between
  guides point to their standalone pages. Other repository links go to GitHub.
- The SVGs come from [docs/logo](../logo/README.md). Layout, syntax colors,
  mobile and print styles live in [style.css](style.css).

### Reviewing the comparison

When a tool changes how it runs code, stores state or handles credentials,
check [the comparison](../compare.md) against upstream documentation.
Verify examples that combine the tool with ansi. Update the date at the
end after reviewing all the sources.

## Reading and sharing

The [book index](http://localhost:8765/ansi/book/) opens each chapter on its
own page. An old bookmark like `/ansi/book/#close-the-terminal` opens the
chapter, or highlights its link in the contents when JavaScript is disabled.
**Read or print the whole book** opens `/ansi/book/print.html`. This copy
uses in-page links and stays out of the sitemap.

The [searchable reference](http://localhost:8765/ansi/reference/) keeps its
original heading and table row anchors. **Guide link** opens a single topic
with its own outline. Use the chapter or guide URL for a social preview.

The build renders [card.html](card.html) with the ansi wordmark and writes
a 1200 × 630 `card.png` next to each `index.html`. The HTML includes Open
Graph and X card tags with absolute image URLs. To preview a card locally,
open [an example PNG](http://localhost:8765/ansi/book/close-the-terminal/card.png).
Edit [chapters.toml](chapters.toml) to customize the text that accompanies a
chapter preview. New chapters use their opening paragraph by default.

### GitHub repository preview

The [repository card](https://rlouf.github.io/ansi/github-social-preview.png)
uses the homepage heading and first sentence at 1280 × 640. Download the PNG,
open [repository settings](https://github.com/rlouf/ansi/settings) and choose
**Social preview → Edit → Upload an image**. GitHub stores its own copy.
Upload the PNG again when the design or wording changes.

## Markdown for agents

Each standalone page has a **Markdown** link and an alternate link in its
HTML head. For example, `/ansi/reference/plugins/` has a Markdown version
at `/ansi/reference/plugins.md`. The same convention applies to chapters.
Links in the Markdown are absolute so a saved copy still points to the
published documentation and repository.

Edit the chapter links in [llms.txt](llms.txt). The builder fills in `{description}`,
`{site}`, `{tasks}` and the reference entries in `{guides}`. The full export at
`/ansi/llms-full.txt` contains the complete book followed by each guide once.
Only the canonical HTML pages belong in the sitemap.

## Running the checks

After building, run the checks in the same environment. The test starts
its own local server.

```sh
python docs/site/test_site.py
```

The checks cover the project URL prefix, internal links and fragments,
chapter navigation, Python syntax, mobile and desktop widths, command and
field searches, and browsing without JavaScript. They verify the social
metadata, PNG dimensions and distinct cards, check the Markdown links and
code fences, and compare the sitemap and canonical links with the expected
routes. Chapter and guide routes are discovered automatically.
When adding a top-level page, include it in the build and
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

Keep the [Google](google943dee6d165470c1.html) and [Bing](BingSiteAuth.xml)
verification files at the site root after verification. The build copies
both files unchanged and leaves them out of the sitemap.

Once the live check passes, submit [sitemap.xml](https://rlouf.github.io/ansi/sitemap.xml)
in [Google Search Console](https://search.google.com/search-console) and
[Bing Webmaster Tools](https://www.bing.com/webmasters/). Use a verified
property covering `https://rlouf.github.io/ansi/`. Record the submission
status and date in the tracking issue. After discovery, use URL Inspection
in both services to check the homepage, book and reference. Record any
indexing errors and unexpected canonical selections.
