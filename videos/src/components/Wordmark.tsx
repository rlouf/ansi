import React from 'react';
import {colors, fonts} from '../theme';

export const Wordmark: React.FC<{size?: number}> = ({size = 40}) => (
  <div style={{fontFamily: fonts.mono, fontWeight: 700, fontSize: size, color: colors.text, letterSpacing: -1}}>
    <span style={{color: colors.accent}}>❯</span> ansi
  </div>
);
