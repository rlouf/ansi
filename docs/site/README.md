# Building the ansi documentation

From the repository root, with Python 3.12, build the static site and serve
it at [localhost:8765/ansi/](http://localhost:8765/ansi/).

```sh
python3 -m venv target/docs-env
. target/docs-env/bin/activate
python -m pip install -r docs/site/requirements.txt
python docs/site/build.py
python -m http.server 8765 --bind 127.0.0.1 --directory target/pages
```

The build writes `target/pages/ansi/`. Only that directory is published.
All local links are relative. The pages need no server-side code, API keys
or runtime. Search runs in the browser over the rendered text.

## Editing the site

- Edit [home.html](home.html) for the documentation directory.
- Edit [book.md](../book.md) for the book. Use `##` for a part, `###` for a
  chapter and `####` for a heading within a chapter. Follow a fenced listing
  with a paragraph in italics for its caption. The build numbers listings and
  chapters, makes the contents and links each chapter to the next.
- Edit the original Markdown guides for the reference. The `GUIDES` mapping
  in [build.py](build.py) sets the order, sidebar labels and link prefixes.
  The build translates links between included documents to local anchors.
  Other repository links go to GitHub.
- The SVGs come from [docs/logo](../logo/README.md). Layout, syntax colors,
  mobile and print styles live in [style.css](style.css).

## Running the checks

After building, run these commands in the same environment. The test starts
its own local server and uses a system `google-chrome` or `chromium`.
If neither is on PATH, run `python -m playwright install chromium` first.

```sh
python -m pip install playwright==1.62.0
python docs/site/test_site.py
```

The checks cover the project URL prefix, internal links and fragments,
chapter navigation, Python syntax, mobile and desktop widths, command and
field searches, and browsing without JavaScript.

## Publishing

In [Settings → Pages](https://github.com/rlouf/ansi/settings/pages), set
**Build and deployment → Source** to **GitHub Actions** once. The
[Documentation workflow](../../.github/workflows/pages.yml) builds and checks
documentation changes on pull requests. A successful build on `main` deploys
to [rlouf.github.io/ansi/](https://rlouf.github.io/ansi/). To publish again
without changing a file, run **Actions → Documentation → Run workflow** on
`main`. Only the deployment job has permission to write Pages.
