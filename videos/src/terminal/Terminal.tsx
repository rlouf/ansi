import React from 'react';
import {useCurrentFrame, useVideoConfig} from 'remotion';
import {ansiPalette, colors, fonts} from '../theme';
import {Recording, Style, screenAt} from './recording';

const cube = [0, 95, 135, 175, 215, 255];

function paletteColour(index: number): string {
  if (index < 16) return ansiPalette[index];
  if (index < 232) {
    const value = index - 16;
    const [r, g, b] = [Math.floor(value / 36), Math.floor(value / 6) % 6, value % 6].map((v) => cube[v]);
    return `rgb(${r},${g},${b})`;
  }
  const grey = 8 + (index - 232) * 10;
  return `rgb(${grey},${grey},${grey})`;
}

function colour(value: number, fallback: string): string {
  if (value < 0) return fallback;
  if (value >= 0x1000000) return `#${(value - 0x1000000).toString(16).padStart(6, '0')}`;
  return paletteColour(value);
}

function css([fg, bg, bold, dim, italic, underline, inverse]: Style): React.CSSProperties {
  let foreground = colour(fg, colors.text);
  let background = colour(bg, 'transparent');
  if (inverse) [foreground, background] = [background === 'transparent' ? colors.window : background, foreground];
  return {
    color: foreground,
    backgroundColor: background,
    fontWeight: bold ? 700 : 400,
    opacity: dim ? 0.6 : 1,
    fontStyle: italic ? 'italic' : 'normal',
    textDecoration: underline ? 'underline' : 'none',
  };
}

type Props = {
  recording: Recording;
  /** The video frame at which the recording starts playing. */
  from?: number;
  fontSize?: number;
  title?: string;
};

const SimulatedBadge: React.FC = () => (
  <div
    style={{
      position: 'absolute',
      right: 18,
      padding: '4px 12px',
      borderRadius: 999,
      border: `1px solid ${colors.windowBorder}`,
      color: colors.muted,
      fontFamily: fonts.sans,
      fontSize: 15,
      letterSpacing: 0.3,
    }}
  >
    simulated session
  </div>
);

/**
 * A terminal window that shows the recording's screen for the current
 * frame. Before `from` it shows the first screen; after the end, the last.
 */
export const Terminal: React.FC<Props> = ({recording, from = 0, fontSize = 24, title}) => {
  const frame = useCurrentFrame();
  const {fps} = useVideoConfig();
  const seconds = Math.max(0, (frame - from) / fps);
  const screen = screenAt(recording, seconds);
  const lineHeight = Math.round(fontSize * 1.32);
  const charWidth = fontSize * 0.6;
  const blink = Math.floor((frame / fps) * 2) % 2 === 0 || seconds - screen.t < 0.5;

  return (
    <div
      style={{
        width: recording.width * charWidth + 64,
        borderRadius: 16,
        background: colors.window,
        border: `1px solid ${colors.windowBorder}`,
        boxShadow: '0 40px 120px rgba(0,0,0,0.55), 0 0 0 1px rgba(255,255,255,0.02)',
        overflow: 'hidden',
      }}
    >
      <div
        style={{
          position: 'relative',
          height: 48,
          background: colors.titleBar,
          display: 'flex',
          alignItems: 'center',
          padding: '0 20px',
          gap: 10,
          borderBottom: `1px solid ${colors.windowBorder}`,
        }}
      >
        {['#ff5f57', '#febc2e', '#28c840'].map((dot) => (
          <div key={dot} style={{width: 14, height: 14, borderRadius: 7, background: dot, opacity: 0.85}} />
        ))}
        <div style={{flex: 1, textAlign: 'center', marginRight: 62, color: colors.muted, fontFamily: fonts.sans, fontSize: 18}}>
          {title ?? recording.title}
        </div>
        {recording.pseudo ? <SimulatedBadge /> : null}
      </div>
      <div style={{position: 'relative', padding: '22px 32px', fontFamily: fonts.mono, fontSize, lineHeight: `${lineHeight}px`}}>
        {screen.rows.map((row, y) => (
          <div key={y} style={{height: lineHeight, whiteSpace: 'pre'}}>
            {row.map(([text, style], index) => (
              <span key={index} style={css(recording.styles[style])}>
                {text}
              </span>
            ))}
          </div>
        ))}
        {screen.cursor && blink ? (
          <div
            style={{
              position: 'absolute',
              left: 32 + screen.cursor[0] * charWidth,
              top: 22 + screen.cursor[1] * lineHeight + 3,
              width: charWidth,
              height: lineHeight - 6,
              background: colors.text,
              opacity: 0.8,
            }}
          />
        ) : null}
      </div>
    </div>
  );
};
