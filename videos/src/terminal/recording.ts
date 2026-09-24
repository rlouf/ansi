import {staticFile} from 'remotion';

/** A text run and the index of its style in `Recording.styles`. */
export type Run = [text: string, style: number];

/** The terminal's screen at time `t`, in seconds from the recording's start. */
export type Screen = {
  t: number;
  rows: Run[][];
  cursor: [x: number, y: number] | null;
};

/** [fg, bg, bold, dim, italic, underline, inverse]: see scripts/frames.mjs. */
export type Style = [number, number, number, number, number, number, number];

/** A recording as scripts/frames.mjs writes it. */
export type Recording = {
  name: string;
  title: string;
  /** The directory the recording ran in, under the demo home. */
  workspace: string;
  /** Written by hand with record/pseudo.py rather than recorded. */
  pseudo: boolean;
  width: number;
  height: number;
  duration: number;
  marks: Record<string, number>;
  styles: Style[];
  frames: Screen[];
};

export async function loadRecording(name: string): Promise<Recording> {
  const response = await fetch(staticFile(`frames/${name}.json`));
  if (!response.ok) {
    throw new Error(`no frames for ${name}: run \`npm run frames\` after recording it`);
  }
  return response.json();
}

/** A recording and its other panes, NAME.1, NAME.2 and so on, if it has any. */
export async function loadPanes(name: string): Promise<Recording[]> {
  const panes = [await loadRecording(name)];
  for (let index = 1; ; index++) {
    const response = await fetch(staticFile(`frames/${name}.${index}.json`));
    if (!response.ok) return panes;
    panes.push(await response.json());
  }
}

/** The screen showing at `seconds`: the last one drawn at or before it. */
export function screenAt(recording: Recording, seconds: number): Screen {
  const {frames} = recording;
  let low = 0;
  let high = frames.length - 1;
  while (low < high) {
    const middle = Math.ceil((low + high) / 2);
    if (frames[middle].t <= seconds) low = middle;
    else high = middle - 1;
  }
  return frames[low];
}

/** When `text` first appears on screen, so a caption can wait for it. */
export function timeOfText(recording: Recording, text: string): number {
  for (const screen of recording.frames) {
    if (screen.rows.some((row) => row.map(([run]) => run).join('').includes(text))) {
      return screen.t;
    }
  }
  throw new Error(`"${text}" never appears in ${recording.name}`);
}

/** The time of a marker the scenario set, as record.py wrote it. */
export function timeOfMark(recording: Recording, mark: string): number {
  const time = recording.marks[mark];
  if (time === undefined) throw new Error(`${recording.name} has no mark "${mark}"`);
  return time;
}
