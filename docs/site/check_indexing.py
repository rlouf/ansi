"""Check the published Pages site with public GET requests, without JavaScript."""

from html.parser import HTMLParser
import re
from urllib.error import HTTPError
from urllib.parse import urljoin
from urllib.request import Request, urlopen
from urllib.robotparser import RobotFileParser
from xml.etree import ElementTree as ET

PUBLIC = "https://rlouf.github.io/ansi/"
ROUTES = ("", "book/", "reference/", "guides/")
CRAWLERS = ("Googlebot", "Bingbot", "OAI-SearchBot", "Claude-SearchBot")
ROBOTS_NAMES = {"robots"} | {agent.lower() for agent in CRAWLERS}
NS = "{http://www.sitemaps.org/schemas/sitemap/0.9}"


class Page(HTMLParser):
    """Read canonical links, crawler directives and paragraph text from raw HTML."""

    def __init__(self):
        super().__init__()
        self.canonicals = []
        self.directives = []
        self.chapters = []
        self.guides = []
        self.tasks = []
        self.markdown = []
        self.paragraphs = []
        self.in_paragraph = False
        self.in_head = False

    def handle_starttag(self, tag, attrs):
        attrs = dict(attrs)
        if tag == "head":
            self.in_head = True
        if tag == "link" and "canonical" in attrs.get("rel", "").lower().split():
            assert self.in_head, "canonical link outside <head>"
            self.canonicals.append(attrs.get("href"))
        if tag == "link" and attrs.get("rel") == "alternate" and attrs.get("type") == "text/markdown":
            assert self.in_head, "Markdown link outside <head>"
            self.markdown.append(attrs.get("href"))
        if tag == "meta" and attrs.get("name", "").lower() in ROBOTS_NAMES:
            self.directives.append(attrs.get("content", ""))
        if tag == "a" and "chapter-link" in attrs.get("class", "").split():
            self.chapters.append(attrs["id"])
        if tag == "article" and "id" in attrs:
            self.chapters.append(attrs["id"])
        if tag in ("article", "section") and "data-guide" in attrs:
            self.guides.append(attrs["data-guide"])
        if tag == "li" and "data-task" in attrs:
            self.tasks.append(attrs["data-task"])
        if tag == "p":
            self.in_paragraph = True

    def handle_endtag(self, tag):
        if tag == "head":
            self.in_head = False
        if tag == "p":
            self.in_paragraph = False

    def handle_data(self, data):
        if self.in_paragraph:
            self.paragraphs.append(data)


def fetch(url, agent):
    request = Request(url, headers={"User-Agent": agent})
    with urlopen(request, timeout=30) as response:
        assert response.status == 200 and response.url == url, (url, response.status, response.url)
        return response.headers, response.read()


def read_robots(agent):
    # The origin's robots.txt governs all GitHub Pages projects on this host.
    url = urljoin(PUBLIC, "/robots.txt")
    try:
        _, body = fetch(url, agent)
    except HTTPError as error:
        if error.code == 404:
            print(f"{agent}: {url} returned 404 (no rules)")
            return
        raise
    rules = RobotFileParser()
    rules.parse(body.decode("utf-8-sig").splitlines())
    return rules


def check_indexing(base, agent="ansi-site-test", rules=None):
    def get(path):
        if rules:
            assert rules.can_fetch(agent, PUBLIC + path), (agent, "blocked by robots.txt", path)
        return fetch(base + path, agent)

    # Compare against the public routes even when serving a local preview.
    def check_page(path):
        url = base + path
        headers, body = get(path)
        assert headers.get_content_type() == "text/html", url
        page = Page()
        page.feed(body.decode("utf-8"))
        page.close()
        assert len(" ".join(page.paragraphs).strip()) > 100, (url, "missing page text")
        assert page.canonicals == [PUBLIC + path], (url, page.canonicals)
        for directive in page.directives + headers.get_all("X-Robots-Tag", []):
            assert not re.search(r"\b(noindex|none)\b", directive, re.I), (url, directive)
        return page

    pages = {path: check_page(path) for path in ROUTES}
    collections = {
        "book/": pages["book/"].chapters,
        "reference/": pages["reference/"].guides,
        "guides/": pages["guides/"].tasks,
    }
    for collection, keys in collections.items():
        assert keys and len(keys) == len(set(keys)), (collection, keys)
        for key in keys:
            assert re.fullmatch(r"[a-z0-9_-]+", key), key
            path = f"{collection}{key}/"
            page = pages[path] = check_page(path)
            assert (page.chapters if collection == "book/" else page.guides) == [key], path
            assert page.markdown == [f"{PUBLIC}{collection}{key}.md"], (path, page.markdown)

    headers, body = get("sitemap.xml")
    assert headers.get_content_type() in ("application/xml", "text/xml"), headers.get("Content-Type")
    root = ET.fromstring(body)
    assert root.tag == NS + "urlset", root.tag
    locations = []
    for entry in root:
        locs = entry.findall(NS + "loc")
        assert entry.tag == NS + "url" and len(locs) == 1 and locs[0].text, ET.tostring(entry)
        locations.append(locs[0].text)
    assert sorted(locations) == sorted(PUBLIC + path for path in pages), locations
    print(f"{agent}: checked {len(locations)} canonical pages and sitemap.xml at {base}")
    return list(pages)


if __name__ == "__main__":
    for crawler in CRAWLERS:
        check_indexing(PUBLIC, crawler, read_robots(crawler))
