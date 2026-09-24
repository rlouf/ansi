import '@fontsource/jetbrains-mono/400.css';
import '@fontsource/jetbrains-mono/700.css';
import '@fontsource/inter/400.css';
import '@fontsource/inter/600.css';
import '@fontsource/inter/800.css';

export const FPS = 30;
export const WIDTH = 1920;
export const HEIGHT = 1080;

export const fonts = {
  mono: '"JetBrains Mono", "DejaVu Sans Mono", monospace',
  sans: 'Inter, "DejaVu Sans", sans-serif',
};

export const colors = {
  backdrop: '#0a0c10',
  backdropGlow: '#16203a',
  window: '#11141b',
  windowBorder: '#262b36',
  titleBar: '#171b24',
  text: '#d8dce4',
  muted: '#8b93a3',
  accent: '#c792ea',
  accent2: '#7fb4ff',
  good: '#8fd694',
};

// The terminal's 16 colours; entries 16-255 follow xterm's standard cube.
export const ansiPalette = [
  '#1c2028', '#f07178', '#8fd694', '#ffcb6b', '#7fb4ff', '#c792ea', '#89ddff', '#d8dce4',
  '#4b5263', '#ff8b92', '#a9e3ad', '#ffd98e', '#9ec7ff', '#d7aef0', '#a7e7ff', '#ffffff',
];
