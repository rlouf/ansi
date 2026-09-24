import React from 'react';
import {interpolate, spring, useCurrentFrame, useVideoConfig} from 'remotion';
import {colors, fonts} from '../theme';

type Props = {text: string; detail?: string};

/**
 * One caption, placed in a <Sequence> for as long as it shows: it rises in
 * and fades out over its last few frames.
 */
export const Caption: React.FC<Props> = ({text, detail}) => {
  const frame = useCurrentFrame();
  const {fps, durationInFrames} = useVideoConfig();
  const enter = spring({frame, fps, config: {damping: 200}, durationInFrames: 14});
  const exit = interpolate(frame, [durationInFrames - 8, durationInFrames], [1, 0], {extrapolateLeft: 'clamp'});
  return (
    <div
      style={{
        position: 'absolute',
        left: 0,
        right: 0,
        bottom: 52,
        textAlign: 'center',
        opacity: enter * exit,
        transform: `translateY(${(1 - enter) * 16}px)`,
      }}
    >
      <div style={{fontFamily: fonts.sans, fontWeight: 600, fontSize: 46, color: colors.text, letterSpacing: -1}}>{text}</div>
      {detail ? <div style={{marginTop: 8, fontFamily: fonts.sans, fontSize: 28, color: colors.muted}}>{detail}</div> : null}
    </div>
  );
};
