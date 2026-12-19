"""Exercise the built site under the GitHub Pages project prefix in Chrome."""

from ast import PyCF_ALLOW_TOP_LEVEL_AWAIT
from functools import partial
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import re
from shutil import which
import struct
from threading import Thread
import tomllib
from urllib.parse import unquote, urlsplit

from markdown_it import MarkdownIt
from playwright.sync_api import expect, sync_playwright

from check_indexing import PUBLIC, ROUTES, check_indexing

PAGES = Path(__file__).resolve().parents[2] / "target/pages"
MD = MarkdownIt("commonmark").enable("table")
TASKS = ("background-sessions", "sandbox-codex", "read-only-mcp", "python-reconnect",
         "python-backend", "schedule-an-agent", "coordinate-agents", "change-a-live-runtime")


def check_published_routes(routes):
    # Keep a record of published URLs independent of the generated index and sitemap.
    guides = ("cli", "sessions", "models", "agents", "plugins", "sdk", "remote",
              "namespace", "quickstart", "concepts", "compare", "harnesses")
    chapters = tomllib.loads(Path(__file__).with_name("chapters.toml").read_text(encoding="utf-8"))
    for collection, keys in (("reference", guides), ("book", chapters), ("guides", TASKS)):
        for key in keys:
            path = f"{collection}/{key}/"
            assert path in routes, f"missing published page: {path}"


def check_card(page, base, path):
    meta = page.locator("head meta[content]").evaluate_all("""tags =>
        Object.fromEntries(tags.map(t => [t.getAttribute("property") || t.name, t.content]))""")
    assert meta["og:url"] == PUBLIC + path
    assert meta["og:type"] == ("website" if path in ROUTES else "article")
    assert meta["og:title"] == meta["twitter:title"] == page.title()
    assert meta["og:description"] == meta["twitter:description"] == meta["description"]
    assert meta["twitter:card"] == "summary_large_image"
    assert meta["og:image"] == meta["twitter:image"] == PUBLIC + path + "card.png"
    assert meta["og:image:alt"] == meta["twitter:image:alt"] and meta["og:image:alt"]
    assert (meta["og:image:width"], meta["og:image:height"]) == ("1200", "630")
    image = page.request.get(base + path + "card.png")
    assert image.ok and image.headers["content-type"] == meta["og:image:type"] == "image/png"
    data = image.body()
    assert data.startswith(b"\x89PNG\r\n\x1a\n") and struct.unpack(">II", data[16:24]) == (1200, 630)
    return data


def check_markdown(page, base, path, links):
    response = page.request.get(base + path)
    assert response.ok and response.url == base + path, path
    assert response.headers["content-type"].split(";")[0] in ("text/plain", "text/markdown"), path
    source = response.text()
    lines = source.splitlines()
    tokens = MD.parse(source)
    assert tokens[0].type == "heading_open" and tokens[0].tag == "h1", path
    code = []
    urls = set()
    for token in tokens:
        if token.type == "fence":
            # CommonMark silently accepts an unterminated fence at end of input.
            last = lines[token.map[1] - 1].strip()
            assert token.map[1] > token.map[0] + 1, (path, token.map)
            assert re.fullmatch(re.escape(token.markup) + "+", last), (path, token.map)
            code.append(token.content.rstrip())
        for child in token.children or []:
            if child.type == "link_open":
                href = child.attrGet("href")
                assert href.startswith("https://"), (path, href)
                urls.add(href)
                if urlsplit(href).netloc == urlsplit(PUBLIC).netloc:
                    assert href.startswith(PUBLIC), (path, href)
                    links.add(base + href.removeprefix(PUBLIC))
    if path.endswith(".md"):
        assert sum(t.type == "heading_open" and t.tag == "h1" for t in tokens) == 1, path
        title = "".join(t.content for t in tokens[1].children)
        assert title == page.locator("h1").text_content(), path
        assert code == [s.rstrip() for s in page.locator("pre code").all_text_contents()], path
    return source, urls, code


def check_links(page, base, routes):
    destinations = {}
    links = set()
    cards = set()
    examples = []
    exports = {}
    for path in [*routes, "book/print.html"]:
        url = base + path
        assert page.goto(url).ok
        if path == "book/print.html":
            expect(page.locator('meta[name="robots"]')).to_have_attribute("content", "noindex,follow")
        else:
            card = check_card(page, base, path)
            assert card not in cards, f"duplicate social card at {url}"
            cards.add(card)
            if path not in ROUTES:
                md = path.rstrip("/") + ".md"
                link = page.locator('article .meta a[href$=".md"]')
                expect(link).to_have_attribute("href", "../" + Path(md).name)
                exports[md], _, code = check_markdown(page, base, md, links)
                examples.extend(code)
        expect(page.locator("h1")).to_have_count(1)
        assert page.locator("header img").evaluate("img => img.naturalWidth > 0")
        assert page.evaluate("document.styleSheets.length > 0")
        ids = page.locator("[id]").evaluate_all("nodes => nodes.map(n => n.id)")
        assert len(ids) == len(set(ids)), f"duplicate id in {url}"
        destinations[urlsplit(url).path] = set(ids)
        links.update(page.locator("a").evaluate_all("nodes => nodes.map(a => a.href)"))
        for width in (320, 390, 1024, 1440):
            page.set_viewport_size({"width": width, "height": 850})
            assert page.evaluate("document.documentElement.scrollWidth <= innerWidth"), (url, width)

    index, urls, _ = check_markdown(page, base, "llms.txt", links)
    full, _, code = check_markdown(page, base, "llms-full.txt", links)
    assert PUBLIC + "llms-full.txt" in urls and "{site}" not in index
    assert PUBLIC + "book/close-the-terminal.md" in urls
    assert code == examples, "full export must contain every example in order"
    for md, source in exports.items():
        if md.startswith(("reference/", "guides/")):
            assert PUBLIC + md in urls and source.strip() in full, md
        else:
            assert "##" + source.splitlines()[0] in full, md
    for asset in [*exports, "llms.txt", "llms-full.txt"]:
        destinations[urlsplit(base + asset).path] = set()

    for link in links:
        url = urlsplit(link)
        if url.netloc != urlsplit(base).netloc:
            assert url.scheme == "https", link
            continue
        assert url.path in destinations, link
        assert not url.fragment or unquote(url.fragment) in destinations[url.path], link


def check_home(page, base):
    page.goto(base)
    description = page.locator("main .lead").inner_text()
    expect(page.locator('meta[name="description"]')).to_have_attribute("content", description)
    data = json.loads(page.locator('head script[type="application/ld+json"]').text_content())
    assert data["@context"] == "https://schema.org" and data["@type"] == "SoftwareSourceCode"
    assert data["name"] == "ansi" and data["description"] == description
    assert data["url"] == PUBLIC and data["codeRepository"] == "https://github.com/rlouf/ansi"
    assert data["license"] == "https://www.apache.org/licenses/LICENSE-2.0"
    assert f"> {description}" in page.request.get(base + "llms.txt").text().splitlines()

    preview = page.request.get(base + "github-social-preview.png")
    assert preview.ok and preview.headers["content-type"] == "image/png"
    data = preview.body()
    assert data.startswith(b"\x89PNG\r\n\x1a\n") and struct.unpack(">II", data[16:24]) == (1280, 640)
    assert len(data) < 1_000_000

    filename = "google943dee6d165470c1.html"
    response = page.request.get(base + filename)
    assert response.status == 200 and response.url == base + filename
    assert response.text() == f"google-site-verification: {filename}"

    bing = Path(__file__).with_name("BingSiteAuth.xml")
    response = page.request.get(base + bing.name)
    assert response.status == 200 and response.url == base + bing.name
    assert response.body() == bing.read_bytes()


def check_book(page, base):
    page.goto(base)
    page.get_by_role("link", name="Read The ansi Book").click()
    expect(page.locator("h1")).to_have_text("The ansi Book")
    chapters = page.locator("#contents a")
    count = chapters.count()
    assert count >= 17
    expect(page.locator("article, pre")).to_have_count(0)
    assert chapters.evaluate_all("""links => links.every(a => a.getAttribute("href") === "./" + a.id + "/")""")
    chapters.first.click()
    expect(page).to_have_url(base + "book/which-build-should-we-ship/")
    page.goto(base + "book/#close-the-terminal")
    expect(page).to_have_url(base + "book/close-the-terminal/")
    page.goto(base + "book/#contents")
    expect(page.locator("#contents")).to_be_in_viewport()
    page.locator('a[href="./print.html"]').click()
    assert chapters.count() == page.locator("article").count() == count
    assert page.locator("article").evaluate_all("""articles => articles.every(article =>
        article.querySelector(".meta a").getAttribute("href") === "./" + article.id + "/")""")
    page.emulate_media(media="print")
    expect(page.locator(".meta a").first).to_be_hidden()
    page.emulate_media(media="screen")
    chapters.first.click()
    expect(page.locator("article:target h2")).to_have_text("Which build should we ship?")
    page.locator("article:target footer a").last.click()
    expect(page.locator("article:target h2")).to_have_text("Close the terminal")
    page.locator("article:target footer a").first.click()
    expect(page.locator("#contents")).to_be_in_viewport()
    for block in page.locator("pre code.language-python").all_text_contents():
        compile(block, "Python listing", "exec")
    page.locator("article footer a").last.click()
    expect(page).to_have_url(base + "reference/")


def check_chapter(page, base):
    page.goto(base + "book/#close-the-terminal")
    page.locator("#contents a:target").click()
    expect(page).to_have_url(base + "book/close-the-terminal/")
    expect(page.locator("h1")).to_have_text("Close the terminal")
    expect(page.locator("article")).to_have_count(1)
    expect(page.locator("figcaption").first).to_contain_text("Listing 2.1")
    page.locator('a[rel="prev"]').click()
    expect(page.locator("h1")).to_have_text("Which build should we ship?")
    page.locator('a[rel="next"]').click()
    expect(page.locator("h1")).to_have_text("Close the terminal")
    page.locator('header a[href="../#contents"]').click()
    expect(page.locator("#contents")).to_be_in_viewport()


def check_guide(page, base):
    page.set_viewport_size({"width": 320, "height": 800})
    page.goto(base)
    page.get_by_role("link", name="How does ansi differ from other tools?").click()
    expect(page).to_have_url(base + "reference/compare/")
    expect(page.locator("article > p").first).to_be_in_viewport(ratio=1)
    page.get_by_role("link", name="ansi run claude or ansi run codex").click()
    expect(page.locator("h3:target")).to_contain_text("Run Claude Code or Codex")
    page.go_back()
    page.get_by_role("link", name="ansi Python SDK").click()
    expect(page.locator("h2:target")).to_contain_text("Run an agent")
    page.go_back()
    page.get_by_role("link", name="wait for an event or a child agent’s result").click()
    expect(page.locator("h3:target")).to_contain_text("Event-driven agent choreography")

    page.goto(base + "reference/")
    expect(page.locator("#search")).to_be_hidden()
    page.locator('#topics a[href="#agents"]').click()
    expect(page.locator("#agents")).to_be_in_viewport()
    page.locator('a[href="./agents/"]').click()
    expect(page).to_have_url(base + "reference/agents/")
    expect(page.locator("h1")).to_have_text("Custom Agents, Skills & Automation")
    expect(page.locator("article[data-guide]")).to_have_count(1)
    page.set_viewport_size({"width": 390, "height": 800})
    page.locator(".outline summary").click()
    page.locator(".outline nav a").first.click()
    expect(page.locator("h2:target")).to_be_in_viewport()
    page.locator('article a[href*="/reference/models/#"]').first.click()
    expect(page.locator(":target")).to_be_in_viewport()


def check_tasks(page, base):
    for path in ("", "guides/", "reference/"):
        page.goto(base + path)
        links = page.locator("[data-task] a").evaluate_all("nodes => nodes.map(a => a.href)")
        assert links == [f"{base}guides/{key}/" for key in TASKS], path
    for key in TASKS:
        page.goto(f"{base}guides/{key}/")
        assert page.locator("article h1").text_content().endswith("?")
        expect(page.locator("article > p").first).to_be_visible()
        expect(page.locator("article pre").first).to_be_visible()
        for block in page.locator("pre code.language-python").all_text_contents():
            compile(block, key, "exec", flags=PyCF_ALLOW_TOP_LEVEL_AWAIT)
        page.locator(".outline summary").click()
        page.locator(".outline nav a").first.click()
        expect(page.locator("h2:target")).to_be_in_viewport()


def check_search(page, base, width):
    page.set_viewport_size({"width": width, "height": 800})
    page.goto(base + "reference/")
    field = page.get_by_role("searchbox")
    page.keyboard.press("/")
    expect(field).to_be_focused()
    first = page.locator("#results a").first
    for query, answer in [
        ("brew install rlouf/tap/ansi", "macOS on Apple Silicon"),
        ("pip install ansi-runtime", "Python SDK"),
        ("--steer", "ansi send --steer"),
        ("ansi_vm_cpus", "ANSI_VM_CPUS"),
        ("session.events", "Python SDK"),
        ("read_only", "sandbox"),
        ("/mailbox/watch", "mailbox/watch"),
        ("Codex CLI", "Claude Code and Codex CLI"),
        ("Claude Code", "Claude Code and Codex CLI"),
        ("Codex SDK", "Agent SDKs"),
        ("Claude Agent SDK", "Agent SDKs"),
        ("OpenHands SDK", "Agent SDKs"),
        ("ansi Python SDK", "ansi Python SDK (experimental)"),
    ]:
        field.fill(query)
        expect(first).to_contain_text(answer)
    field.fill("LangGraph")
    field.press("Enter")
    expect(page.locator('[data-guide="compare"] h3:target')).to_have_text("LangGraph")
    field.fill("missing-test-xyz")
    expect(page.get_by_role("status")).to_contain_text("No results")
    field.press("Escape")
    expect(page.locator("#topics")).to_be_visible()
    field.fill("attach --shell")
    field.press("Enter")
    expect(page.locator("tr:target")).to_contain_text("ansi attach --shell")
    expect(page.locator("tr:target")).to_be_in_viewport()
    if width < 900:
        page.locator(".index-link").click()
        expect(field).to_be_in_viewport()
    field.fill("recover a specific turn")
    field.press("Enter")
    expect(page).to_have_url(base + "guides/python-reconnect/")
    page.locator("header img").click()
    expect(page).to_have_url(base)


def run(browser, base):
    routes = check_indexing(base)
    check_published_routes(routes)
    errors = []
    page = browser.new_page()
    page.on("pageerror", lambda exc: errors.append(str(exc)))
    page.on("response", lambda response: errors.append(response.url) if response.status >= 400 else None)
    check_links(page, base, routes)
    check_book(page, base)
    for width in (1280, 390):
        check_search(page, base, width)
    assert not errors, errors
    page = browser.new_page(java_script_enabled=False)
    check_home(page, base)
    check_chapter(page, base)
    check_guide(page, base)
    check_tasks(page, base)


if __name__ == "__main__":
    handler = partial(SimpleHTTPRequestHandler, directory=str(PAGES))
    with ThreadingHTTPServer(("127.0.0.1", 0), handler) as server, sync_playwright() as pw:
        Thread(target=server.serve_forever, daemon=True).start()
        chrome = which("google-chrome") or which("chromium")
        browser = pw.chromium.launch(executable_path=chrome)
        try:
            run(browser, f"http://127.0.0.1:{server.server_port}/ansi/")
        finally:
            browser.close()
            server.shutdown()
    print("Documentation checks passed.")
