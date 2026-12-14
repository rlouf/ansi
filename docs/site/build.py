"""Build the static Pages site, social cards and sitemap from the repository's Markdown."""

from base64 import b64encode
from copy import deepcopy
from dataclasses import dataclass
from html import escape
from pathlib import Path
import re
from shutil import copyfile, which
from textwrap import shorten
import tomllib
from urllib.parse import urlsplit
from xml.etree import ElementTree as ET

from markdown_it import MarkdownIt
from playwright.sync_api import sync_playwright
from pygments import highlight
from pygments.formatters import HtmlFormatter
from pygments.lexers import get_lexer_by_name

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
OUT = ROOT / "target/pages/ansi"
SITE = "https://rlouf.github.io/ansi/"
REPO = "https://github.com/rlouf/ansi"
BOOK = ROOT / "docs/book.md"
DESCRIPTIONS = tomllib.loads((HERE / "chapters.toml").read_text(encoding="utf-8"))

# The short keys are public fragments. Keep them stable when a guide moves.
GUIDES = {
    "cli": ("Command line", "docs/cli-reference.md"),
    "sessions": ("Sessions and shells", "docs/sessions-and-workflows.md"),
    "models": ("Models and ansi.toml", "docs/models-and-environment.md"),
    "agents": ("Agents, skills and events", "docs/agents-and-automation.md"),
    "plugins": ("Plugins and MCP", "docs/plugins.md"),
    "sdk": ("Python SDK", "sdk/python/README.md"),
    "remote": ("Remote runtime and ACP", "docs/remote-runtime.md"),
    "namespace": ("9P namespace", "spec/namespace-v1.md"),
    "quickstart": ("Quickstart", "docs/quickstart.md"),
    "concepts": ("How ansi works", "docs/how-ansi-thinks.md"),
    "harnesses": ("Other harnesses", "docs/coming-from-other-harnesses.md"),
}
KEYS = {ROOT / path: key for key, (_, path) in GUIDES.items()}


@dataclass
class Page:
    route: str
    title: str
    description: str
    body: str
    card_title: str
    chapter_number: str = ""
    chapter_label: str = ""

    @property
    def section(self):
        return self.route.partition("/")[0] or "home"


def code(source, language, _attrs):
    if not language or language == "text":
        return escape(source)
    return highlight(source, get_lexer_by_name(language), HtmlFormatter(nowrap=True))


# With raw HTML disabled, markdown-it produces an XHTML fragment we can walk
# to link headings, preserve inline formatting and remap repository links.
MD = MarkdownIt("commonmark", {"html": False, "highlight": code}).enable("table")


def text(node):
    return " ".join("".join(node.itertext()).split())


def slug(label):
    return re.sub(r"[^\w -]", "", label.lower()).strip().replace(" ", "-")


def html(node):
    return ET.tostring(node, encoding="unicode", method="html")


def permalink(node, anchor):
    node.set("id", anchor)
    link = ET.Element("a", href=f"#{anchor}")
    link.text, node.text = node.text, None
    link.extend(node)
    node[:] = [link]


def read(path):
    doc = ET.fromstring("<main>" + MD.render(path.read_text(encoding="utf-8")) + "</main>")
    for link in doc.iter("a"):
        url = urlsplit(link.get("href"))
        if url.scheme or url.netloc:
            continue
        target = (path.parent / url.path).resolve() if url.path else path
        suffix = f"#{url.fragment}" if url.fragment else ""
        if target in KEYS:
            section = "-" + url.fragment if url.fragment else ""
            href = f"../reference/#{KEYS[target]}{section}"
        elif target == BOOK:
            href = "../book/" + suffix
        else:
            if not target.exists():
                raise ValueError(f"{path}: missing link target {target}")
            kind = "tree" if target.is_dir() else "blob"
            href = f"{REPO}/{kind}/main/{target.relative_to(ROOT)}{suffix}"
        link.set("href", href)
    return doc


def chapter_page(chapters, index):
    # A fragment never reaches a social crawler. Give the same article its own
    # address and navigation without changing the continuous edition.
    article = deepcopy(chapters[index])
    heading = article.find("h2")
    title = text(heading)
    heading.tag = "h1"
    for subheading in article.findall("h3"):
        subheading.tag = "h2"
    for link in article.iter("a"):
        href = link.get("href")
        if href.startswith("../"):
            link.set("href", "../" + href)
    footer = ET.SubElement(article, "footer")
    if index:
        previous = chapters[index - 1].get("id")
        ET.SubElement(footer, "a", href=f"../{previous}/", rel="prev").text = "← Previous"
    else:
        ET.SubElement(footer, "a", href="../#contents").text = "↑ Contents"
    if index + 1 < len(chapters):
        following = chapters[index + 1]
        link = ET.SubElement(footer, "a", href=f"../{following.get('id')}/", rel="next")
        link.text = text(following.find("h2")) + " →"
    else:
        ET.SubElement(footer, "a", href="../../reference/").text = "Search the reference →"

    anchor = article.get("id")
    description = DESCRIPTIONS.get(anchor) or shorten(text(article.find("p")), width=180, placeholder="…")
    return Page(
        route=f"book/{anchor}/",
        title=f"{title} — The ansi Book",
        description=description,
        body=html(article),
        card_title=title,
        chapter_number=f"{index + 1:02}",
        chapter_label=text(article.find("div")),
    )


def book():
    doc = read(BOOK)
    doc[1].set("class", "lead")
    toc = ET.Element("nav", id="contents", attrib={"aria-label": "Book contents"})
    introduction, chapters = [], []
    for node in doc:
        if node.tag == "h2":
            part = text(node)
            toc.append(node)
            items = ET.SubElement(toc, "ol", start=str(len(chapters) + 1))
        elif node.tag == "h3":
            title = text(node)
            anchor = slug(title)
            ET.SubElement(ET.SubElement(items, "li"), "a", href="#" + anchor).text = title
            article = ET.Element("article", id=anchor)
            chapters.append(article)
            meta = ET.SubElement(article, "div", {"class": "meta"})
            meta.text = f"Chapter {len(chapters):02} / {part}"
            node.tag = "h2"
            node.set("class", "chapter-title")
            article.append(node)
            listing = 0
        elif not chapters:
            introduction.append(html(node))
        elif node.tag == "pre":
            listing += 1
            figure = ET.SubElement(article, "figure")
            figure.append(node)
            caption = ET.SubElement(figure, "figcaption")
            caption.text = f"Listing {len(chapters)}.{listing}"
        elif (
            article[-1].tag == "figure" and node.tag == "p"
            and len(node) == 1 and node[0].tag == "em"
            and not node.text and not node[0].tail
        ):
            caption.text += " · " + text(node)
        else:
            if node.tag == "h4":
                node.tag = "h3"
            article.append(node)
    pages = [chapter_page(chapters, i) for i in range(len(chapters))]
    for i, article in enumerate(chapters):
        link = ET.SubElement(article.find("div"), "a", href=f"./{article.get('id')}/")
        link.set("aria-label", f"Chapter link for {pages[i].card_title}")
        link.text = "Chapter link ↗"
        footer = ET.SubElement(article, "footer")
        ET.SubElement(footer, "a", href="#contents").text = "↑ Contents"
        if i + 1 < len(chapters):
            following = chapters[i + 1]
            link = ET.SubElement(footer, "a", href="#" + following.get("id"))
            link.text = text(following.find("h2")) + " →"
        else:
            ET.SubElement(footer, "a", href="../reference/").text = "Search the reference →"
    combined = "\n".join(introduction + [html(toc)] + [html(chapter) for chapter in chapters])
    return combined, pages


def reference():
    topics, guides = [], []
    counts = {}

    def unique(anchor):
        counts[anchor] = counts.get(anchor, 0) + 1
        return anchor if counts[anchor] == 1 else f"{anchor}-{counts[anchor] - 1}"

    for key, (title, path) in GUIDES.items():
        topics.append(f'<a href="#{key}">{escape(title)}</a>')
        doc = read(ROOT / path)
        doc.tag = "section"
        doc.set("data-topic", title)
        for node in doc:
            if node.tag in ("h1", "h2", "h3"):
                anchor = unique(key if node.tag == "h1" else key + "-" + slug(text(node)))
                node.tag = "h" + str(int(node.tag[1]) + 1)
                permalink(node, anchor)
            elif node.tag == "table":
                for row in node.findall("tbody/tr"):
                    row.set("id", unique(anchor + "-" + slug(text(row[0]))))
        guides.append(html(doc))
    return f"""
    <aside id="index" aria-label="Reference index">
      <input hidden type="search" id="search" aria-label="Search the reference"
             placeholder="Search the reference" autocomplete="off" aria-controls="results">
      <div role="status" id="status"></div>
      <nav id="topics" aria-label="Topics">{''.join(topics)}</nav>
      <nav id="results" aria-label="Search results" hidden></nav>
    </aside>
    <article>
      <h1>ansi reference</h1>
      {''.join(guides)}
    </article>
    <a class="index-link" href="#index">↑ Index</a>
    <script defer src="../search.js"></script>"""


def render_cards(pages):
    # Embed the local wordmark so rendering never fetches a network asset.
    logo = b64encode((ROOT / "docs/logo/ansi-wordmark-black.svg").read_bytes()).decode()
    template = (HERE / "card.html").read_text(encoding="utf-8")
    with sync_playwright() as pw:
        chrome = which("google-chrome") or which("chromium")
        browser = pw.chromium.launch(executable_path=chrome)
        canvas = browser.new_page(viewport={"width": 1200, "height": 630})
        canvas.set_content(template.replace(
            "../logo/ansi-wordmark-black.svg", "data:image/svg+xml;base64," + logo
        ))
        for page in pages:
            canvas.evaluate("render", {
                "kind": "chapter" if page.chapter_number else page.section,
                "title": page.card_title,
                "subtitle": page.chapter_label or page.description,
                "number": page.chapter_number,
            })
            canvas.screenshot(path=OUT / page.route / "card.png")
        browser.close()


def write_page(page):
    name = page.section
    base = "../" * page.route.count("/") or "./"
    canonical = SITE + page.route
    directory = OUT / page.route
    directory.mkdir(parents=True, exist_ok=True)
    label = "" if name == "home" else f" / {name}"
    if name == "book":
        contents = "../#contents" if page.chapter_number else "#contents"
        nav = f'<a href="{base}reference/">Reference</a><a href="{contents}">Contents ↓</a>'
    else:
        nav = '<a href="../book/">Book</a>' if name == "reference" else ""
        nav += f'<a href="{REPO}">GitHub ↗</a>'
    title = escape(page.title)
    description = escape(page.description)
    alt = escape(f"The ansi Book, {page.chapter_label}. {page.card_title}") if page.chapter_number else title
    (directory / "index.html").write_text(f"""<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <title>{title}</title>
  <meta name="description" content="{description}">
  <link rel="canonical" href="{canonical}">
  <meta property="og:site_name" content="ansi">
  <meta property="og:type" content="{'article' if page.chapter_number else 'website'}">
  <meta property="og:url" content="{canonical}">
  <meta property="og:title" content="{title}">
  <meta property="og:description" content="{description}">
  <meta property="og:image" content="{canonical}card.png">
  <meta property="og:image:type" content="image/png">
  <meta property="og:image:width" content="1200">
  <meta property="og:image:height" content="630">
  <meta property="og:image:alt" content="{alt}">
  <meta name="twitter:card" content="summary_large_image">
  <meta name="twitter:title" content="{title}">
  <meta name="twitter:description" content="{description}">
  <meta name="twitter:image" content="{canonical}card.png">
  <meta name="twitter:image:alt" content="{alt}">
  <link rel="icon" href="{base}ansi-symbol-black.svg" type="image/svg+xml">
  <link rel="stylesheet" href="{base}style.css">
</head>
<body class="{name}{' chapter' if page.chapter_number else ''}">
  <header>
    <a href="{base}" aria-label="ansi documentation"><img src="{base}ansi-wordmark-black.svg"
       width="84" height="28" alt="ansi"></a>{label}
    <nav aria-label="Site">{nav}</nav>
  </header>
  <main>
{page.body}
  </main>
</body>
</html>
""", encoding="utf-8")
    return canonical


if __name__ == "__main__":
    # Only the canonical HTML pages rendered in this build belong in the sitemap.
    combined, chapters = book()
    pages = [
        Page("", "ansi documentation", "Run AI agents in isolated Linux workspaces.",
             (HERE / "home.html").read_text(encoding="utf-8"), "Documentation"),
        Page("book/", "The ansi Book", "From a failing test to automated code review.",
             combined, "The ansi Book"),
        Page("reference/", "ansi reference", "Commands, agent configuration and the Python SDK.",
             reference(), "Reference"),
        *chapters,
    ]
    sitemap = ET.Element("urlset", xmlns="http://www.sitemaps.org/schemas/sitemap/0.9")
    for page in pages:
        canonical = write_page(page)
        ET.SubElement(ET.SubElement(sitemap, "url"), "loc").text = canonical
    render_cards(pages)
    ET.indent(sitemap)
    ET.ElementTree(sitemap).write(OUT / "sitemap.xml", encoding="utf-8", xml_declaration=True)
    for asset in ("style.css", "search.js"):
        copyfile(HERE / asset, OUT / asset)
    for asset in ("ansi-wordmark-black.svg", "ansi-symbol-black.svg"):
        copyfile(ROOT / "docs/logo" / asset, OUT / asset)
    print(f"Built {OUT}")
