"""Exercise the built site under the GitHub Pages project prefix in Chrome."""

from functools import partial
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from shutil import which
import struct
from threading import Thread
from urllib.parse import unquote, urlsplit

from playwright.sync_api import expect, sync_playwright

from check_indexing import PUBLIC, check_indexing

PAGES = Path(__file__).resolve().parents[2] / "target/pages"


def check_card(page, base, path):
    meta = page.locator("head meta[content]").evaluate_all("""tags =>
        Object.fromEntries(tags.map(t => [t.getAttribute("property") || t.name, t.content]))""")
    assert meta["og:url"] == PUBLIC + path
    assert meta["og:type"] == ("article" if path.startswith("book/") and path != "book/" else "website")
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


def check_links(page, base, routes):
    destinations = {}
    links = set()
    cards = set()
    for path in routes:
        url = base + path
        assert page.goto(url).ok
        card = check_card(page, base, path)
        assert card not in cards, f"duplicate social card at {url}"
        cards.add(card)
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

    for link in links:
        url = urlsplit(link)
        if url.netloc != urlsplit(base).netloc:
            assert url.scheme == "https", link
            continue
        assert url.path in destinations, link
        assert not url.fragment or unquote(url.fragment) in destinations[url.path], link


def check_book(page, base):
    page.goto(base)
    page.get_by_role("link", name="Read The ansi Book").click()
    expect(page.locator("h1")).to_have_text("The ansi Book")
    chapters = page.locator("#contents a")
    assert chapters.count() == page.locator("article").count() >= 17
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
    page.locator("article:target .meta a").click()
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


def check_search(page, base, width):
    page.set_viewport_size({"width": width, "height": 800})
    page.goto(base + "reference/")
    field = page.get_by_role("searchbox")
    page.keyboard.press("/")
    expect(field).to_be_focused()
    first = page.locator("#results a").first
    for query, answer in [
        ("brew install rlouf/tap/ansi", "macOS on Apple Silicon"),
        ("--steer", "ansi send --steer"),
        ("ansi_vm_cpus", "ANSI_VM_CPUS"),
        ("session.events", "Python SDK"),
        ("read_only", "sandbox"),
        ("/mailbox/watch", "mailbox/watch"),
    ]:
        field.fill(query)
        expect(first).to_contain_text(answer)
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
    page.locator("header img").click()
    expect(page).to_have_url(base)


def run(browser, base):
    routes = check_indexing(base)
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
    check_chapter(page, base)
    page.goto(base + "reference/")
    expect(page.locator("#search")).to_be_hidden()
    page.locator('#topics a[href="#agents"]').click()
    expect(page.locator("#agents")).to_be_in_viewport()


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
