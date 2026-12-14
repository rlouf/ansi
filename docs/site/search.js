// Index the rendered reference so a search result always has a real destination.
// A command or a configuration field deserves a more precise link than its table.
const entries = [];
const clean = node => node.textContent.trim().replace(/\s+/g, " ");

function entry(node, title, context, body = "") {
  const item = { href: node.getAttribute("href") || "#" + node.id, title, context, body };
  entries.push(item);
  return item;
}

for (const guide of document.querySelectorAll("article section")) {
  let section;
  const topic = guide.dataset.topic;
  for (const node of guide.children) {
    if (node.matches("h2,h3,h4")) {
      section = entry(node, clean(node), topic);
    } else if (node.matches("table")) {
      for (const row of node.tBodies[0].rows) {
        entry(row, clean(row.cells[0]), topic, Array.from(row.cells).slice(1).map(clean).join(" "));
      }
    } else if (!node.matches("nav")) {
      section.body += " " + clean(node);
    }
  }
}

for (const item of document.querySelectorAll("[data-task]")) {
  const link = item.querySelector("a");
  entry(link, clean(link), "Task guides", clean(item.querySelector("span")));
}

const input = document.getElementById("search");
const topics = document.getElementById("topics");
const results = document.getElementById("results");
const statusLine = document.getElementById("status");

function search() {
  const query = input.value.toLowerCase().trim().replace(/\s+/g, " ");
  results.replaceChildren();
  topics.hidden = Boolean(query);
  results.hidden = !query;
  statusLine.textContent = "";
  if (!query) return;

  const terms = query.split(" ");
  const hits = [];
  for (const item of entries) {
    const label = item.title.toLowerCase();
    // Namespace tables omit the leading slash used in the guest shell.
    const title = item.context === "9P namespace" && query.startsWith("/") ? "/" + label : label;
    const body = item.body.toLowerCase();
    if (!terms.every(term => title.includes(term) || body.includes(term))) continue;
    const rank = title === query ? 0
      : title.startsWith(query) ? 1
      : title.includes(query) ? 2
      : terms.every(term => title.includes(term)) ? 3
      : body.includes(query) ? 4 : 5;
    hits.push({ item, rank });
  }

  statusLine.textContent = hits.length
    ? `${hits.length} result${hits.length === 1 ? "" : "s"}`
    : "No results. Try a command, setting or path.";
  for (const { item, rank } of hits.sort((a, b) => a.rank - b.rank)) {
    const link = document.createElement("a");
    link.href = item.href;
    link.textContent = item.title;
    const detail = document.createElement("small");
    detail.textContent = item.context;
    if (rank > 3) {
      const term = terms.find(word => !item.title.toLowerCase().includes(word));
      const start = Math.max(0, item.body.toLowerCase().indexOf(term) - 24);
      const excerpt = item.body.slice(start, start + 80).trim();
      detail.textContent += " · " + (start ? "…" : "") + excerpt + (start + 80 < item.body.length ? "…" : "");
    }
    link.append(detail);
    results.append(link);
  }
  results.scrollTop = 0;
}

input.hidden = false;
input.addEventListener("input", search);
input.addEventListener("keydown", event => {
  if (event.key === "Escape") {
    input.value = "";
    search();
  }
  if (event.key === "Enter") results.firstElementChild?.click();
  if (event.key === "ArrowDown" && results.firstElementChild) {
    event.preventDefault();
    results.firstElementChild.focus();
  }
});
document.addEventListener("keydown", event => {
  if (event.key === "/" && !event.ctrlKey && !event.altKey && !event.metaKey && event.target !== input) {
    event.preventDefault();
    input.focus();
    input.select();
  }
});
document.querySelector(".index-link").addEventListener("click", () => input.focus());
search();
