import React from 'react';
import {AbsoluteFill, CalculateMetadataFunction, Sequence, interpolate, spring, useCurrentFrame, useVideoConfig} from 'remotion';
import {Backdrop} from './components/Backdrop';
import {Caption} from './components/Caption';
import {EndCard} from './components/EndCard';
import {TitleCard} from './components/TitleCard';
import {Terminal} from './terminal/Terminal';
import {Recording, loadRecording, timeOfMark, timeOfText} from './terminal/recording';
import {FPS} from './theme';

/** When a caption appears: at a scenario mark, or when text reaches the screen. */
export type Cue = ({mark: string} | {text: string}) & {
  caption: string;
  detail?: string;
  /** Seconds after the moment; negative to lead it. */
  offset?: number;
};

export type EpisodeSpec = {
  id: string;
  episode: number;
  title: string;
  subtitle?: string;
  /** A recording's name under public/frames. */
  recording: string;
  cues: Cue[];
  next?: string;
  fontSize?: number;
};

export type EpisodeProps = EpisodeSpec & {loaded?: Recording};

const TITLE = 3 * FPS;
const LEAD_IN = Math.round(0.7 * FPS);
const TAIL = 3 * FPS;
const END = 5 * FPS;
const LONGEST_CAPTION = 5 * FPS;

const replayLength = (recording: Recording) => Math.ceil(recording.duration * FPS) + LEAD_IN + TAIL;

export const calculateEpisodeMetadata: CalculateMetadataFunction<EpisodeProps> = async ({props}) => {
  const loaded = await loadRecording(props.recording);
  return {durationInFrames: TITLE + replayLength(loaded) + END, props: {...props, loaded}};
};

function cueFrame(recording: Recording, cue: Cue): number {
  const seconds = 'mark' in cue ? timeOfMark(recording, cue.mark) : timeOfText(recording, cue.text);
  return LEAD_IN + Math.round((seconds + (cue.offset ?? 0)) * FPS);
}

const Replay: React.FC<{spec: EpisodeSpec; recording: Recording}> = ({spec, recording}) => {
  const frame = useCurrentFrame();
  const {fps, durationInFrames} = useVideoConfig();
  const enter = spring({frame, fps, config: {damping: 200}, durationInFrames: 20});
  const exit = interpolate(frame, [durationInFrames - 12, durationInFrames], [1, 0], {extrapolateLeft: 'clamp'});
  const drift = interpolate(frame, [0, durationInFrames], [1, 1.03]);
  const starts = spec.cues.map((cue) => cueFrame(recording, cue));
  return (
    <AbsoluteFill>
      <AbsoluteFill style={{alignItems: 'center', paddingTop: 56, opacity: exit}}>
        <div style={{opacity: enter, transform: `translateY(${(1 - enter) * 40}px) scale(${(0.97 + 0.03 * enter) * drift})`, transformOrigin: '50% 0%'}}>
          <Terminal recording={recording} from={LEAD_IN} fontSize={spec.fontSize ?? 25} title={`~/${recording.workspace}`} />
        </div>
      </AbsoluteFill>
      {spec.cues.map((cue, index) => {
        const start = starts[index];
        const end = Math.min(starts[index + 1] ?? durationInFrames, start + LONGEST_CAPTION, durationInFrames);
        return (
          <Sequence key={index} from={start} durationInFrames={Math.max(1, end - start)} layout="none">
            <Caption text={cue.caption} detail={cue.detail} />
          </Sequence>
        );
      })}
    </AbsoluteFill>
  );
};

export const Episode: React.FC<EpisodeProps> = ({loaded, ...spec}) => {
  if (!loaded) throw new Error('the recording loads in calculateMetadata');
  const replay = replayLength(loaded);
  return (
    <Backdrop>
      <Sequence durationInFrames={TITLE}>
        <TitleCard episode={spec.episode} title={spec.title} subtitle={spec.subtitle} />
      </Sequence>
      <Sequence from={TITLE} durationInFrames={replay}>
        <Replay spec={spec} recording={loaded} />
      </Sequence>
      <Sequence from={TITLE + replay} durationInFrames={END}>
        <EndCard next={spec.next} />
      </Sequence>
    </Backdrop>
  );
};
