// Replays each recording in public/recordings through a headless xterm and
// writes the screen after every output event to public/frames/<name>.json.
// The video draws those screens, so a redraw, a colour, or a cursor move is
// shown exactly as the terminal showed it; nothing is re-typeset by hand.
//
// Pauses longer than IDLE_LIMIT seconds are shortened to it, as asciinema's
// idle_time_limit does; everything else keeps the recording's timing.

import fs from 'node:fs';
import path from 'node:path';
import xterm from '@xterm/headless';

const {Terminal} = xterm;
const IDLE_LIMIT = 3.0;
const root = path.resolve(import.meta.dirname, '..', 'public');
const input = path.join(root, 'recordings');
const output = path.join(root, 'frames');

// A colour is -1 for the default, 0-255 for a palette entry, or 0x1000000
// plus the RGB value for true colour.
const colour = (isDefault, isRgb, value) => (isDefault ? -1 : isRgb ? 0x1000000 + value : value);

function screen(term, styles, styleIndex) {
  const buffer = term.buffer.active;
  const cell = buffer.getNullCell();
  const rows = [];
  for (let y = 0; y < term.rows; y++) {
    const line = buffer.getLine(buffer.baseY + y);
    const runs = [];
    for (let x = 0; x < term.cols; x++) {
      line.getCell(x, cell);
      if (cell.getWidth() === 0) continue;
      const style = [
        colour(cell.isFgDefault(), cell.isFgRGB(), cell.getFgColor()),
        colour(cell.isBgDefault(), cell.isBgRGB(), cell.getBgColor()),
        cell.isBold() ? 1 : 0,
        cell.isDim() ? 1 : 0,
        cell.isItalic() ? 1 : 0,
        cell.isUnderline() ? 1 : 0,
        cell.isInverse() ? 1 : 0,
      ].join(',');
      if (!styleIndex.has(style)) {
        styleIndex.set(style, styles.length);
        styles.push(style.split(',').map(Number));
      }
      const index = styleIndex.get(style);
      const text = cell.getChars() || ' ';
      const last = runs[runs.length - 1];
      if (last && last[1] === index) last[0] += text;
      else runs.push([text, index]);
    }
    const last = runs[runs.length - 1];
    if (last && styles[last[1]].every((value, i) => value === (i < 2 ? -1 : 0))) {
      last[0] = last[0].trimEnd();
      if (!last[0]) runs.pop();
    }
    rows.push(runs);
  }
  const hidden = term._core?.coreService?.isCursorHidden ?? false;
  return {rows, cursor: hidden ? null : [buffer.cursorX, buffer.cursorY]};
}

async function convert(file) {
  const [header, ...lines] = fs.readFileSync(path.join(input, file), 'utf8').trim().split('\n');
  const {width, height, title, workspace, pseudo = false} = JSON.parse(header);
  const term = new Terminal({cols: width, rows: height, allowProposedApi: true, scrollback: 1000});
  const styles = [];
  const styleIndex = new Map();
  const frames = [];
  const marks = {};
  let clock = 0;
  let previous = 0;
  let last = '';
  for (const line of lines) {
    const [time, kind, data] = JSON.parse(line);
    clock += Math.min(time - previous, IDLE_LIMIT);
    previous = time;
    if (kind === 'm') {
      marks[data] = clock;
      continue;
    }
    if (kind !== 'o') continue;
    await new Promise((resolve) => term.write(data, resolve));
    const shown = screen(term, styles, styleIndex);
    const key = JSON.stringify(shown);
    if (key === last) continue;
    last = key;
    frames.push({t: Math.round(clock * 1000) / 1000, ...shown});
  }
  const name = path.basename(file, '.cast');
  const result = {name, title, workspace, pseudo, width, height, duration: clock, marks, styles, frames};
  fs.writeFileSync(path.join(output, `${name}.json`), JSON.stringify(result));
  console.log(`${name}: ${frames.length} screens, ${clock.toFixed(1)}s`);
}

fs.mkdirSync(output, {recursive: true});
for (const file of fs.readdirSync(input).filter((f) => f.endsWith('.cast')).sort()) {
  await convert(file);
}
