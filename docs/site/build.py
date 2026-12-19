"""Build the static Pages site, social cards and sitemap from the repository's Markdown."""

from base64 import b64encode
from copy import deepcopy
from dataclasses import dataclass
from html import escape
import json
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

# The short keys are public paths and fragments. Keep them stable when a guide moves.
GUIDES = {
    "cli": ("Command line", "docs/cli-reference.md",
            "Look up commands, flags, shortcuts and environment variables."),
    "sessions": ("Sessions and shells", "docs/sessions-and-workflows.md",
                 "Start a background session, reconnect and take over the shell."),
    "models": ("Models and ansi.toml", "docs/models-and-environment.md",
               "Choose a model, configure the VM and protect workspace files."),
    "agents": ("Agents, skills and events", "docs/agents-and-automation.md",
               "Define agents, teach skills and automate work with events and schedules."),
    "plugins": ("Plugins and MCP", "docs/plugins.md",
                "Connect a service or MCP server and grant tools to an agent."),
    "sdk": ("Python SDK", "sdk/python/README.md",
            "Submit a turn from Python and collect the result from another process."),
    "remote": ("Remote runtime and ACP", "docs/remote-runtime.md",
               "Connect a client or editor to a runtime over an SSH tunnel."),
    "namespace": ("9P namespace", "spec/namespace-v1.md",
                  "Inspect sessions, read event streams and invoke tools over 9P."),
    "quickstart": ("Quickstart", "docs/quickstart.md",
                   "Install ansi, connect a model and run your first session."),
    "concepts": ("How ansi works", "docs/how-ansi-thinks.md",
                 "Explore the runtime, the Linux workspace and the host’s role."),
    "compare": ("How does ansi differ from other tools?", "docs/compare.md",
                "See what the ansi runtime adds to Claude Code and Codex CLI, and how it works with agent SDKs."),
    "harnesses": ("Codex CLI and Claude Code", "docs/coming-from-other-harnesses.md",
                  "Run your coding CLI inside ansi or connect an editor through ACP."),
}
KEYS = {ROOT / path: key for key, (_, path, _) in GUIDES.items()}
TASKS = {
    "background-sessions": ("Run an agent in the background",
                            "Disconnect, steer a named session, borrow its shell and collect the answer."),
    "sandbox-codex": ("Run Codex CLI in a Linux microVM",
                      "Check which files the sandbox can edit and how Codex reaches its model."),
    "read-only-mcp": ("Grant read-only access to MCP tools",
                      "Connect a service on the host and check which tools one agent can use."),
    "python-reconnect": ("Recover a specific turn from Python",
                         "Save a receipt, retry a lost reply and collect the original answer after a follow-up."),
    "python-backend": ("Call an agent from a Python backend",
                       "Connect over a Unix socket or SSH tunnel, track progress and cancel on timeout."),
    "schedule-an-agent": ("Run an agent on a schedule",
                          "Test a weekly cron job, set its timezone and find the result."),
    "coordinate-agents": ("Coordinate agents with a local event",
                          "Follow a manager, three child sessions, a mailbox watch and a deadline."),
    "change-a-live-runtime": ("Change a runtime that has live sessions",
                              "Reload the project, restart with a new release, follow its trial and go back."),
}
TASK_DIR = ROOT / "docs/guides"


@dataclass
class Page:
    route: str
    title: str
    description: str
    body: str
    card_title: str
    markdown: str = ""
    chapter_number: str = ""
    chapter_label: str = ""

    @property
    def section(self):
        return self.route.partition("/")[0] or "home"

    @property
    def markdown_path(self):
        return self.route.rstrip("/") + ".md"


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


def destination(path, href):
    url = urlsplit(href)
    if url.scheme or url.netloc:
        return href
    target = (path.parent / url.path).resolve() if url.path else path
    suffix = f"#{url.fragment}" if url.fragment else ""
    if target in KEYS:
        key = KEYS[target]
        section = f"#{key}-{url.fragment}" if url.fragment else ""
        return f"{SITE}reference/{key}/{section}"
    if target.parent == TASK_DIR and target.stem in TASKS and target.suffix == ".md":
        return f"{SITE}guides/{target.stem}/{suffix}"
    if target == BOOK:
        if url.fragment in DESCRIPTIONS:
            return f"{SITE}book/{url.fragment}/"
        return SITE + "book/" + suffix
    if not target.exists():
        raise ValueError(f"{path}: missing link target {target}")
    kind = "tree" if target.is_dir() else "blob"
    return f"{REPO}/{kind}/main/{target.relative_to(ROOT)}{suffix}"


def read(path):
    """Keep Markdown portable and HTML navigable under the local Pages prefix."""
    source = path.read_text(encoding="utf-8")
    lines = source.splitlines(keepends=True)
    tokens = MD.parse(source)
    for block in tokens:
        if block.type != "inline":
            continue
        for link in block.children:
            if link.type != "link_open":
                continue
            href = link.attrGet("href")
            public = destination(path, href)
            if public.startswith(SITE):
                link.attrSet("href", "../" + public.removeprefix(SITE))
            else:
                link.attrSet("href", public)
            # Only edit links in their original prose block. Leave examples,
            # table escapes and fenced code in the author's own Markdown.
            if public != href:
                start, end = block.map
                for i in range(start, end):
                    lines[i] = lines[i].replace(f"]({href})", f"]({public})")
    rendered = MD.renderer.render(tokens, MD.options, {})
    return ET.fromstring("<main>" + rendered + "</main>"), "".join(lines)


def chapter_sources(source):
    # Split on real headings, even when a fenced example contains "###".
    lines = source.splitlines(keepends=True)
    start = None
    for token in MD.parse(source):
        if token.type != "heading_open" or token.level:
            continue
        line = token.map[0]
        if token.tag in ("h2", "h3"):
            if start is not None:
                yield "".join(lines[start:line]).rstrip() + "\n"
            start = line if token.tag == "h3" else None
        if token.tag in ("h3", "h4"):
            lines[line] = lines[line][2:]
    if start is not None:
        yield "".join(lines[start:]).rstrip() + "\n"


def nested_copy(node):
    """A standalone chapter or guide is one directory deeper than its collection."""
    copy = deepcopy(node)
    for link in copy.iter("a"):
        href = link.get("href")
        if href.startswith("../"):
            link.set("href", "../" + href)
    return copy


def chapter_page(chapters, index, markdown):
    article = nested_copy(chapters[index])
    anchor = article.get("id")
    meta = article.find("div")
    label = text(meta)
    ET.SubElement(meta, "a", href=f"../{anchor}.md").text = "Markdown ↗"
    # A downloaded chapter may start halfway through the book's example.
    # Give the reader a way back to its context and a URL to cite.
    heading_line, body = markdown.split("\n", 1)
    origin = f"[The ansi Book]({SITE}book/) · [{label}]({SITE}book/{anchor}/)"
    markdown = f"{heading_line}\n\n{origin}\n{body}"
    heading = article.find("h2")
    title = text(heading)
    heading.tag = "h1"
    for subheading in article.findall("h3"):
        subheading.tag = "h2"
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

    description = DESCRIPTIONS.get(anchor) or shorten(text(article.find("p")), width=180, placeholder="…")
    return Page(
        route=f"book/{anchor}/",
        title=f"{title} — The ansi Book",
        description=description,
        body=html(article),
        card_title=title,
        markdown=markdown,
        chapter_number=f"{index + 1:02}",
        chapter_label=label,
    )


def book(doc, source):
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
    pages = [
        chapter_page(chapters, i, md)
        for i, md in zip(range(len(chapters)), chapter_sources(source), strict=True)
    ]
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
    continuous = "\n".join(introduction + [html(toc)] + [html(chapter) for chapter in chapters])
    # On the book landing page the chapter URLs are the primary navigation.
    # Keep each old fragment on its link for bookmarks and script-free readers.
    for link, chapter in zip(toc.iter("a"), chapters, strict=True):
        key = chapter.get("id")
        link.set("id", key)
        link.set("class", "chapter-link")
        link.set("href", f"./{key}/")
    start = f"""<nav class="start" aria-label="Read the book">
      <a href="./{chapters[0].get('id')}/">Start reading →</a>
      <a href="./print.html">Read or print the whole book</a>
    </nav>"""
    index = "\n".join([*introduction, start, html(toc), '<script defer src="../book.js"></script>'])
    return index, continuous, pages


def guide_page(key, title, description, section, source, collection="reference"):
    doc = nested_copy(section)
    doc.tag = "article"
    outline = ET.Element("nav", {"aria-label": "On this page"})
    for node in doc:
        if collection == "reference" and node.tag in ("h2", "h3", "h4"):
            node.tag = "h" + str(int(node.tag[1]) - 1)
        if node.tag == "h2":
            ET.SubElement(outline, "a", href="#" + node.get("id")).text = text(node)
    nav = ET.Element("nav", {"class": "meta", "aria-label": "Guide"})
    back = "← Search reference" if collection == "reference" else "← All guides"
    ET.SubElement(nav, "a", href="../").text = back
    ET.SubElement(nav, "a", href=f"../{key}.md").text = "Markdown ↗"
    doc.insert(0, nav)
    compact = ET.Element("details", {"class": "outline"})
    ET.SubElement(compact, "summary").text = "On this page"
    compact.append(outline)
    doc.insert(2, compact)
    return Page(
        route=f"{collection}/{key}/",
        title=f"{title} — ansi {collection}",
        description=description,
        body=f"""
    <aside id="index">
      <div class="meta">On this page</div>
      {html(outline)}
    </aside>
    {html(doc)}""",
        card_title=title,
        markdown=source,
    )


def task_pages():
    for key, (title, description) in TASKS.items():
        doc, source = read(TASK_DIR / f"{key}.md")
        doc.set("data-guide", key)
        for heading in doc.findall("h2"):
            permalink(heading, slug(text(heading)))
        yield guide_page(key, title, description, doc, source, "guides")


def task_links(base):
    listing = ET.Element("ul", {"class": "tasks"})
    for key, (title, description) in TASKS.items():
        item = ET.SubElement(listing, "li", {"data-task": key})
        ET.SubElement(item, "a", href=f"{base}guides/{key}/").text = title
        ET.SubElement(item, "span").text = description
    return html(listing)


def reference():
    topics, guides, pages = [], [], []
    counts = {}

    def unique(anchor):
        counts[anchor] = counts.get(anchor, 0) + 1
        return anchor if counts[anchor] == 1 else f"{anchor}-{counts[anchor] - 1}"

    for key, (title, path, description) in GUIDES.items():
        topics.append(f'<a href="#{key}">{escape(title)}</a>')
        doc, source = read(ROOT / path)
        doc.tag = "section"
        doc.set("data-topic", title)
        doc.set("data-guide", key)
        for node in doc:
            if node.tag in ("h1", "h2", "h3"):
                anchor = unique(key if node.tag == "h1" else key + "-" + slug(text(node)))
                node.tag = "h" + str(int(node.tag[1]) + 1)
                permalink(node, anchor)
            elif node.tag == "table":
                for row in node.findall("tbody/tr"):
                    row.set("id", unique(anchor + "-" + slug(text(row[0]))))
        pages.append(guide_page(key, title, description, doc, source))
        nav = ET.Element("nav", {"class": "meta", "aria-label": title})
        ET.SubElement(nav, "a", href=f"./{key}/").text = "Guide link ↗"
        ET.SubElement(nav, "a", href=f"./{key}.md").text = "Markdown ↗"
        doc.insert(1, nav)
        guides.append(html(doc))
    combined = f"""
    <aside id="index" aria-label="Reference index">
      <input hidden type="search" id="search" aria-label="Search the reference"
             placeholder="Search the reference" autocomplete="off" aria-controls="results">
      <div role="status" id="status"></div>
      <nav id="topics" aria-label="Topics">{''.join(topics)}<a href="#guides">Task guides</a></nav>
      <nav id="results" aria-label="Search results" hidden></nav>
    </aside>
    <article>
      <h1>ansi reference</h1>
      {''.join(guides)}
      <nav aria-label="Task guides">
        <h2 id="guides">Task guides</h2>
        {task_links("../")}
      </nav>
    </article>
    <a class="index-link" href="#index">↑ Index</a>
    <script defer src="../search.js"></script>"""
    return combined, pages


def homepage():
    template = (HERE / "home.html").read_text(encoding="utf-8")
    home = ET.fromstring(f"<main>{template}</main>")
    return Page(
        route="",
        title="ansi — Open-source runtime for AI agents",
        description=text(home.find("p[@class='lead']")),
        body=template.replace("{tasks}", task_links("./")),
        card_title=text(home.find("h1")),
    )


def source_metadata(description):
    data = {
        "@context": "https://schema.org",
        "@type": "SoftwareSourceCode",
        "name": "ansi",
        "description": description,
        "url": SITE,
        "codeRepository": REPO,
        "license": "https://www.apache.org/licenses/LICENSE-2.0",
        "programmingLanguage": "Rust",
    }
    payload = json.dumps(data).replace("<", "\\u003c")
    return f'\n  <script type="application/ld+json">{payload}</script>'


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
        # GitHub uses a separately uploaded 2:1 image for the repository.
        home = next(page for page in pages if not page.route)
        canvas.set_viewport_size({"width": 1280, "height": 640})
        canvas.evaluate("render", {
            "kind": "home",
            "repository": REPO.removeprefix("https://"),
            "title": home.card_title,
            "subtitle": home.description.split(".", 1)[0] + ".",
        })
        canvas.screenshot(path=OUT / "github-social-preview.png")
        browser.close()


def write_page(page, *, print_edition=False):
    name = page.section
    base = "../" * page.route.count("/") or "./"
    canonical = SITE + page.route
    directory = OUT / page.route
    directory.mkdir(parents=True, exist_ok=True)
    label = "" if name == "home" else f" / {name}"
    if print_edition:
        nav = '<a href="./">Book index</a><a href="#contents">Contents ↓</a>'
    elif name == "book":
        nav = f'<a href="{base}reference/">Reference</a>'
        nav += ('<a href="../#contents">Contents ↑</a>' if page.chapter_number
                else '<a href="#contents">Contents ↓</a>')
    elif name == "guides":
        nav = f'<a href="{base}book/">Book</a><a href="{base}reference/">Reference</a>'
    else:
        nav = f'<a href="{base}book/">Book</a>' if name == "reference" else ""
        nav += f'<a href="{REPO}">GitHub ↗</a>'
    classes = name
    if name == "guides":
        classes += " reference" if page.markdown else " home"
    alternate = ""
    if page.markdown:
        classes += " chapter" if page.chapter_number else " guide"
        alternate = f'\n  <link rel="alternate" type="text/markdown" href="{SITE}{page.markdown_path}">'
        (OUT / page.markdown_path).write_text(page.markdown, encoding="utf-8")
    title = escape(page.title)
    description = escape(page.description)
    alt = escape(f"The ansi Book, {page.chapter_label}. {page.card_title}") if page.chapter_number else title
    filename = "print.html" if print_edition else "index.html"
    indexing = ('<meta name="robots" content="noindex,follow">' if print_edition
                else f'<link rel="canonical" href="{canonical}">')
    (directory / filename).write_text(f"""<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <title>{title}</title>
  <meta name="description" content="{description}">
  {indexing}{alternate}{source_metadata(page.description) if name == "home" else ""}
  <meta property="og:site_name" content="ansi">
  <meta property="og:type" content="{'article' if page.markdown else 'website'}">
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
<body class="{classes}">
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


def markdown_links(pages):
    return "\n".join(
        f"- [{page.card_title}]({SITE}{page.markdown_path}) — {page.description}"
        for page in pages
    )


def write_indexes(description, book_text, guides, tasks):
    overview = (HERE / "llms.txt").read_text(encoding="utf-8").format(
        description=description, site=SITE, guides=markdown_links(guides), tasks=markdown_links(tasks),
    )
    (OUT / "llms.txt").write_text(overview, encoding="utf-8")
    documents = [book_text, *(page.markdown for page in guides + tasks)]
    full = "\n\n---\n\n".join(doc.strip() for doc in documents)
    (OUT / "llms-full.txt").write_text(full + "\n", encoding="utf-8")


if __name__ == "__main__":
    # Only the canonical HTML pages rendered in this build belong in the sitemap.
    doc, book_text = read(BOOK)
    index, continuous, chapters = book(doc, book_text)
    searchable, guides = reference()
    tasks = list(task_pages())
    home = homepage()
    directory = f"""<h1>ansi guides</h1>
    <p class="lead">Pick a task to try in your workspace. Each guide includes commands,
      the result to look for and what to check if it doesn’t work.</p>
    {task_links("../")}"""
    pages = [
        home,
        Page("book/", "The ansi Book", "From a failing test to automated code review.",
             index, "The ansi Book"),
        Page("reference/", "ansi reference", "Commands, agent configuration and the Python SDK.",
             searchable, "Reference"),
        Page("guides/", "ansi guides", "Step-by-step examples for sessions, tools and automation.",
             directory, "Task guides"),
        *chapters,
        *guides,
        *tasks,
    ]
    sitemap = ET.Element("urlset", xmlns="http://www.sitemaps.org/schemas/sitemap/0.9")
    for page in pages:
        canonical = write_page(page)
        ET.SubElement(ET.SubElement(sitemap, "url"), "loc").text = canonical
    write_page(Page("book/", "The ansi Book — Print edition", "Read or print the complete ansi Book.",
                    continuous, "The ansi Book"), print_edition=True)
    write_indexes(home.description, book_text, guides, tasks)
    render_cards(pages)
    ET.indent(sitemap)
    ET.ElementTree(sitemap).write(OUT / "sitemap.xml", encoding="utf-8", xml_declaration=True)
    for asset in ("style.css", "book.js", "search.js", "google943dee6d165470c1.html", "BingSiteAuth.xml"):
        copyfile(HERE / asset, OUT / asset)
    for asset in ("ansi-wordmark-black.svg", "ansi-symbol-black.svg"):
        copyfile(ROOT / "docs/logo" / asset, OUT / asset)
    print(f"Built {OUT}")
