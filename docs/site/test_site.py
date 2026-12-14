"""Exercise the built site under the GitHub Pages project prefix in Chrome."""

from functools import partial
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from shutil import which
from threading import Thread
from urllib.parse import unquote, urlsplit

from playwright.sync_api import expect, sync_playwright

from check_indexing import ROUTES, check_indexing

PAGES = Path(__file__).resolve().parents[2] / "target/pages"


def check_links(page, base):
    destinations = {}
    links = set()
    for path in ROUTES:
        url = base + path
        assert page.goto(url).ok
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
    check_indexing(base)
    errors = []
    page = browser.new_page()
    page.on("pageerror", lambda exc: errors.append(str(exc)))
    page.on("response", lambda response: errors.append(response.url) if response.status >= 400 else None)
    check_links(page, base)
    check_book(page, base)
    for width in (1280, 390):
        check_search(page, base, width)
    assert not errors, errors
    page = browser.new_page(java_script_enabled=False)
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
