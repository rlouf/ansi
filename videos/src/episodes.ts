import {EpisodeSpec} from './Episode';

// One entry per video. Each names a recording made by record/record.py and
// times its captions to that recording's marks or to text on its screen.
export const episodes: EpisodeSpec[] = [
  {
    id: 'E01-AgentIsASession',
    episode: 1,
    title: 'An agent is a session.',
    subtitle: 'Work with it in your terminal. Come back to it later.',
    recording: '01_agent_is_a_session',
    cues: [
      {mark: 'pipe', offset: 0.3, caption: 'Pipe in the evidence.', detail: 'Failing tests go straight to the agent.'},
      {text: '◌ running', caption: 'It works one shell command at a time.', detail: 'Every command is shown as it runs.'},
      {text: 'Fixed escaped', offset: 0.2, caption: 'The answer lands on stdout.', detail: 'Progress stays on stderr.'},
      {mark: 'continue', offset: 0.3, caption: 'Come back to the same session.', detail: 'ansi --continue picks up where you left off.'},
      {text: 'Yes. Both', offset: 0.2, caption: 'It remembers what it did.'},
      {mark: 'diff', offset: 0.3, caption: 'The change is in your working tree.', detail: 'Review it like any other diff.'},
    ],
    next: 'It behaves like a Unix tool',
  },
];
