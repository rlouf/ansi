// Old bookmarks pointed into the continuous book. Only follow chapter links
// from our table of contents, leaving #contents and unknown fragments alone.
function openChapter() {
  const chapter = document.getElementById(location.hash.slice(1));
  if (chapter?.matches("#contents a")) location.replace(chapter.href);
}

window.addEventListener("hashchange", openChapter);
openChapter();
