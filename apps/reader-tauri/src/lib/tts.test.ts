import { describe, expect, it } from 'vitest';
import {
  ReaderTtsController,
  pickPreferredVoice,
  splitTextIntoSentences,
  type SpeechSynthesisLike,
  type SpeechUtteranceLike,
  type SpeechVoiceLike,
  type TtsStateSnapshot,
} from './tts';

describe('tts utilities & controller', () => {
  it('splits English and CJK text into clean speakable sentences', () => {
    const en = splitTextIntoSentences('Dr. Smith arrived early. Did he bring the archive?\nYes!');
    expect(en).toEqual(['Dr. Smith arrived early.', 'Did he bring the archive?', 'Yes!']);

    const ja = splitTextIntoSentences('吾輩は猫である。名前はまだ無い！本当に？');
    expect(ja).toEqual(['吾輩は猫である。', '名前はまだ無い！', '本当に？']);

    const longSentence = 'word '.repeat(80).trim();
    const chunks = splitTextIntoSentences(longSentence);
    expect(chunks.length).toBeGreaterThan(1);
    for (const c of chunks) {
      expect(c.length).toBeLessThanOrEqual(260);
    }
  });

  it('prefers exact locale match and local offline voices', () => {
    const voices: SpeechVoiceLike[] = [
      { voiceURI: 'remote-en', name: 'Remote EN', lang: 'en-US', localService: false, default: true },
      { voiceURI: 'local-en-gb', name: 'Local GB', lang: 'en-GB', localService: true, default: false },
      { voiceURI: 'local-fr', name: 'Local FR', lang: 'fr-FR', localService: true, default: false },
    ];
    expect(pickPreferredVoice(voices, 'fr-FR', 'en-US')?.voiceURI).toBe('local-fr');
    expect(pickPreferredVoice(voices, 'en-GB', 'en-US')?.voiceURI).toBe('local-en-gb');
    expect(pickPreferredVoice(voices, 'en', 'en-US')?.voiceURI).toBe('local-en-gb');
    expect(pickPreferredVoice([], 'en', 'en')).toBeNull();
  });

  it('manages play, auto-advance, pause, resume, rate, skip, and stop', () => {
    const spoken: SpeechUtteranceLike[] = [];
    let cancelled = 0;
    let paused = 0;
    let resumed = 0;
    const synth: SpeechSynthesisLike = {
      getVoices: () => [
        { voiceURI: 'v1', name: 'Offline EN', lang: 'en-US', localService: true, default: true },
      ],
      speak: (u) => {
        spoken.push(u);
      },
      cancel: () => {
        cancelled++;
      },
      pause: () => {
        paused++;
      },
      resume: () => {
        resumed++;
      },
    };
    const states: TtsStateSnapshot[] = [];
    const ctrl = new ReaderTtsController({
      synth,
      createUtterance: (text) => ({
        text,
        rate: 1,
        lang: 'en',
        voice: null,
        onend: null,
        onerror: null,
      }),
      onState: (s) => states.push(s),
    });

    ctrl.play(['First sentence.', 'Second sentence.', 'Third sentence.'], 0, 'en-US');
    expect(ctrl.snapshot().status).toBe('playing');
    expect(ctrl.snapshot().sentenceIndex).toBe(0);
    expect(spoken.at(-1)?.text).toBe('First sentence.');

    ctrl.pause();
    expect(paused).toBe(1);
    expect(ctrl.snapshot().status).toBe('paused');

    ctrl.resume();
    expect(resumed).toBe(1);
    expect(ctrl.snapshot().status).toBe('playing');

    ctrl.setRate(1.5);
    expect(spoken.at(-1)?.rate).toBe(1.5);

    // Simulate utterance finishing -> auto advances to index 1
    spoken.at(-1)?.onend?.();
    expect(ctrl.snapshot().sentenceIndex).toBe(1);
    expect(spoken.at(-1)?.text).toBe('Second sentence.');

    ctrl.next();
    expect(ctrl.snapshot().sentenceIndex).toBe(2);
    ctrl.prev();
    expect(ctrl.snapshot().sentenceIndex).toBe(1);

    ctrl.stop();
    expect(cancelled).toBeGreaterThan(0);
    expect(ctrl.snapshot().status).toBe('idle');
    expect(states.length).toBeGreaterThan(4);
  });
});
