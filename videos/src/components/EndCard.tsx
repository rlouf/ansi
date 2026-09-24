import React from 'react';
import {AbsoluteFill, spring, useCurrentFrame, useVideoConfig} from 'remotion';
import {colors, fonts} from '../theme';
import {Wordmark} from './Wordmark';

export const INSTALL = 'curl -fsSL https://raw.githubusercontent.com/ansi-ai/ansi/main/install.sh | sh';

/** The closing card every episode shares: tagline, install line, next up. */
export const EndCard: React.FC<{next?: string}> = ({next}) => {
  const frame = useCurrentFrame();
  const {fps} = useVideoConfig();
  const shown = spring({frame, fps, config: {damping: 200}});
  const later = spring({frame: frame - 12, fps, config: {damping: 200}});
  return (
    <AbsoluteFill style={{alignItems: 'center', justifyContent: 'center'}}>
      <div style={{opacity: shown, transform: `scale(${0.96 + 0.04 * shown})`}}>
        <Wordmark size={64} />
      </div>
      <div style={{marginTop: 24, fontFamily: fonts.sans, fontWeight: 800, fontSize: 64, color: colors.text, letterSpacing: -2, opacity: shown}}>
        An agent is a session.
      </div>
      <div
        style={{
          marginTop: 56,
          padding: '20px 32px',
          borderRadius: 12,
          background: colors.window,
          border: `1px solid ${colors.windowBorder}`,
          fontFamily: fonts.mono,
          fontSize: 24,
          color: colors.text,
          opacity: later,
        }}
      >
        <span style={{color: colors.accent}}>❯ </span>
        {INSTALL}
      </div>
      <div style={{marginTop: 28, fontFamily: fonts.sans, fontSize: 28, color: colors.muted, opacity: later}}>github.com/ansi-ai/ansi</div>
      {next ? (
        <div style={{position: 'absolute', bottom: 64, fontFamily: fonts.sans, fontSize: 26, color: colors.muted, opacity: later}}>
          Next: <span style={{color: colors.text}}>{next}</span>
        </div>
      ) : null}
    </AbsoluteFill>
  );
};
