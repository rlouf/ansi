# Logo

ansi's logo is drawn on a pixel grid: black or white, with one orange
accent (`#E35A26`), the block cursor.

| File | What | Use on |
|---|---|---|
| `ansi-symbol-black.svg` | The symbol: a block cursor between two brackets | Light backgrounds |
| `ansi-symbol-white.svg` | The symbol | Dark backgrounds |
| `ansi-wordmark-black.svg` | The wordmark: ANSI, with the I drawn as the cursor | Light backgrounds |
| `ansi-wordmark-white.svg` | The wordmark | Dark backgrounds |

Use the symbol where space is square (favicons, avatars, app icons) and the
wordmark where the name is written out. They share the orange cursor, so
they are not set side by side.

The files are pixel art: each unit of the `viewBox` is one cell. Scale them
by whole multiples of the grid (13 × 12 for the symbol, 23 × 7 for the
wordmark) to keep the edges crisp, and keep a clear space of at least two
cells around them. Don't recolour, outline or redraw them.
