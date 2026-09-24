import React from 'react';
import {AbsoluteFill, interpolate, spring, useCurrentFrame, useVideoConfig} from 'remotion';
import {colors, fonts} from '../theme';
import {Wordmark} from './Wordmark';

type Props = {episode: number; title: string; subtitle?: string};

/** The opening card: the series' wordmark, the episode, and its one idea. */
export const TitleCard: React.FC<Props> = ({episode, title, subtitle}) => {
  const frame = useCurrentFrame();
  const {fps, durationInFrames} = useVideoConfig();
  const rise = spring({frame, fps, config: {damping: 200}});
  const late = spring({frame: frame - 10, fps, config: {damping: 200}});
  const out = interpolate(frame, [durationInFrames - 10, durationInFrames], [1, 0], {extrapolateLeft: 'clamp'});
  return (
    <AbsoluteFill style={{alignItems: 'center', justifyContent: 'center', opacity: out}}>
      <div style={{opacity: rise, transform: `translateY(${(1 - rise) * 20}px)`}}>
        <Wordmark size={36} />
      </div>
      <div
        style={{
          marginTop: 28,
          fontFamily: fonts.sans,
          fontWeight: 800,
          fontSize: 96,
          color: colors.text,
          letterSpacing: -3,
          opacity: late,
          transform: `translateY(${(1 - late) * 30}px)`,
        }}
      >
        {title}
      </div>
      {subtitle ? (
        <div style={{marginTop: 18, fontFamily: fonts.sans, fontSize: 34, color: colors.muted, opacity: late}}>{subtitle}</div>
      ) : null}
      <div style={{position: 'absolute', bottom: 64, fontFamily: fonts.mono, fontSize: 22, color: colors.muted, opacity: late}}>
        {String(episode).padStart(2, '0')} / 10
      </div>
    </AbsoluteFill>
  );
};
