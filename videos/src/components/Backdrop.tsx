import React from 'react';
import {AbsoluteFill} from 'remotion';
import {colors} from '../theme';

export const Backdrop: React.FC<{children?: React.ReactNode}> = ({children}) => (
  <AbsoluteFill
    style={{
      background: `radial-gradient(1200px 700px at 50% 30%, ${colors.backdropGlow} 0%, ${colors.backdrop} 70%)`,
    }}
  >
    {children}
  </AbsoluteFill>
);
