import React from 'react';
import {Composition} from 'remotion';
import {Episode, EpisodeProps, calculateEpisodeMetadata} from './Episode';
import {episodes} from './episodes';
import {FPS, HEIGHT, WIDTH} from './theme';

export const Root: React.FC = () => (
  <>
    {episodes.map((spec) => (
      <Composition
        key={spec.id}
        id={spec.id}
        component={Episode}
        defaultProps={spec as EpisodeProps}
        calculateMetadata={calculateEpisodeMetadata}
        durationInFrames={1}
        fps={FPS}
        width={WIDTH}
        height={HEIGHT}
      />
    ))}
  </>
);
