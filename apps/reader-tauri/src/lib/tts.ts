/**
 * Offline Read-Aloud Text-to-Speech (`window.speechSynthesis`) utilities and controller.
 * Zero network calls, graceful degradation when Speech Synthesis is unavailable.
 */

export type TtsStatus = 'idle' | 'playing' | 'paused';

export interface TtsStateSnapshot {
  supported: boolean;
  status: TtsStatus;
  sentenceIndex: number;
  totalSentences: number;
  currentSentence: string;
  rate: number;
  voiceURI: string | null;
}

export interface SpeechVoiceLike {
  voiceURI: string;
  name: string;
  lang: string;
  localService: boolean;
  default: boolean;
}

export interface SpeechUtteranceLike {
  text: string;
  rate: number;
  lang: string;
  voice: SpeechVoiceLike | null;
  onend: (() => void) | null;
  onerror: (() => void) | null;
}

export interface SpeechSynthesisLike {
  getVoices(): SpeechVoiceLike[];
  speak(utterance: SpeechUtteranceLike): void;
  cancel(): void;
  pause(): void;
  resume(): void;
}

const MAX_CHUNK_CHARS = 260;

/**
 * Splits plain text into speakable sentence chunks handling Latin & CJK punctuation and line breaks.
 */
export function splitTextIntoSentences(rawText: string): string[] {
  const cleaned = rawText.replace(/\r\n/g, '\n').replace(/[ \t]+/g, ' ').trim();
  if (!cleaned) return [];

  const blocks = cleaned
    .split(/\n+/)
    .map((b) => b.trim())
    .filter(Boolean);

  const rawParts: string[] = [];
  for (const block of blocks) {
    // Split on sentence-ending punctuation (ASCII + CJK full-width) while keeping punctuation attached.
    const matches = block.match(/[^.!?。！？…]+(?:[.!?。！？…]+["'”’)\]]*|$)/g);
    if (!matches) {
      rawParts.push(block);
      continue;
    }
    for (const m of matches) {
      const s = m.trim();
      if (!s) continue;
      if (s.length <= MAX_CHUNK_CHARS) {
        rawParts.push(s);
      } else {
        // Sub-split overly long sentences on commas/semicolons/spaces so TTS stays responsive.
        let rest = s;
        while (rest.length > MAX_CHUNK_CHARS) {
          const slice = rest.slice(0, MAX_CHUNK_CHARS);
          const breakIdx = Math.max(
            slice.lastIndexOf('; '),
            slice.lastIndexOf(', '),
            slice.lastIndexOf('、'),
            slice.lastIndexOf('，'),
            slice.lastIndexOf(' ')
          );
          const cut = breakIdx > 60 ? breakIdx + 1 : MAX_CHUNK_CHARS;
          rawParts.push(rest.slice(0, cut).trim());
          rest = rest.slice(cut).trim();
        }
        if (rest) rawParts.push(rest);
      }
    }
  }

  // Merge tiny standalone fragments (e.g. "Dr.", "I.", "1.") with the following sentence.
  const merged: string[] = [];
  for (let i = 0; i < rawParts.length; i++) {
    const cur = rawParts[i];
    if (cur.length <= 4 && i + 1 < rawParts.length) {
      rawParts[i + 1] = `${cur} ${rawParts[i + 1]}`.trim();
    } else if (cur.length <= 3 && merged.length > 0 && merged[merged.length - 1].length < MAX_CHUNK_CHARS) {
      merged[merged.length - 1] = `${merged[merged.length - 1]} ${cur}`.trim();
    } else {
      merged.push(cur);
    }
  }
  return merged;
}

function normLang(lang: string | null | undefined): string {
  return (lang ?? '').trim().toLowerCase().replace(/_/g, '-');
}

/**
 * Ranks available SpeechSynthesis voices: exact locale match > primary language match >
 * local offline voice > browser default.
 */
export function pickPreferredVoice(
  voices: ReadonlyArray<SpeechVoiceLike>,
  bookLang: string | null | undefined,
  uiLocale: string
): SpeechVoiceLike | null {
  if (voices.length === 0) return null;
  const target = normLang(bookLang) || normLang(uiLocale) || 'en';
  const primary = target.split('-')[0] ?? 'en';

  const score = (v: SpeechVoiceLike): number => {
    const vl = normLang(v.lang);
    const vp = vl.split('-')[0] ?? '';
    let s = 0;
    if (vl === target) s += 100;
    else if (vp && vp === primary) s += 60;
    if (v.localService) s += 20;
    if (v.default) s += 5;
    return s;
  };

  let best = voices[0];
  let bestScore = score(best);
  for (let i = 1; i < voices.length; i++) {
    const sc = score(voices[i]);
    if (sc > bestScore) {
      best = voices[i];
      bestScore = sc;
    }
  }
  return best;
}

export class ReaderTtsController {
  private synth: SpeechSynthesisLike | null;
  private createUtterance: (text: string) => SpeechUtteranceLike;
  private onState: (snap: TtsStateSnapshot) => void;
  private sentences: string[] = [];
  private sentenceIndex = 0;
  private status: TtsStatus = 'idle';
  private rate = 1.0;
  private voiceURI: string | null = null;
  private lang = 'en';
  private generation = 0;

  constructor(options: {
    synth?: SpeechSynthesisLike | null;
    createUtterance?: (text: string) => SpeechUtteranceLike;
    onState: (snap: TtsStateSnapshot) => void;
  }) {
    this.onState = options.onState;
    if (options.synth !== undefined) {
      this.synth = options.synth;
    } else if (typeof window !== 'undefined' && 'speechSynthesis' in window) {
      this.synth = window.speechSynthesis as unknown as SpeechSynthesisLike;
    } else {
      this.synth = null;
    }
    this.createUtterance =
      options.createUtterance ??
      ((text: string) => new SpeechSynthesisUtterance(text) as unknown as SpeechUtteranceLike);
  }

  get supported(): boolean {
    return this.synth !== null;
  }

  snapshot(): TtsStateSnapshot {
    return {
      supported: this.supported,
      status: this.status,
      sentenceIndex: this.sentenceIndex,
      totalSentences: this.sentences.length,
      currentSentence: this.sentences[this.sentenceIndex] ?? '',
      rate: this.rate,
      voiceURI: this.voiceURI,
    };
  }

  getVoices(): SpeechVoiceLike[] {
    return this.synth ? this.synth.getVoices() : [];
  }

  private emit() {
    this.onState(this.snapshot());
  }

  play(sentences: string[], startIndex = 0, lang?: string | null) {
    if (!this.synth) return;
    if (lang) this.lang = normLang(lang) || 'en';
    this.sentences = sentences.filter((s) => s.trim().length > 0);
    if (this.sentences.length === 0) {
      this.stop();
      return;
    }
    this.sentenceIndex = Math.max(0, Math.min(startIndex, this.sentences.length - 1));
    this.status = 'playing';
    this.speakCurrent();
  }

  private speakCurrent() {
    if (!this.synth) return;
    const text = this.sentences[this.sentenceIndex];
    if (!text) {
      this.stop();
      return;
    }
    const gen = ++this.generation;
    this.synth.cancel();
    const utt = this.createUtterance(text);
    utt.rate = this.rate;
    utt.lang = this.lang;
    const voices = this.synth.getVoices();
    if (this.voiceURI) {
      const match = voices.find((v) => v.voiceURI === this.voiceURI);
      if (match) utt.voice = match;
    } else {
      const preferred = pickPreferredVoice(voices, this.lang, this.lang);
      if (preferred) {
        utt.voice = preferred;
        this.voiceURI = preferred.voiceURI;
      }
    }
    utt.onend = () => {
      if (gen !== this.generation || this.status !== 'playing') return;
      if (this.sentenceIndex + 1 < this.sentences.length) {
        this.sentenceIndex++;
        this.speakCurrent();
      } else {
        this.status = 'idle';
        this.sentenceIndex = 0;
        this.emit();
      }
    };
    utt.onerror = () => {
      if (gen !== this.generation) return;
      this.status = 'idle';
      this.emit();
    };
    this.emit();
    this.synth.speak(utt);
  }

  pause() {
    if (!this.synth || this.status !== 'playing') return;
    this.synth.pause();
    this.status = 'paused';
    this.emit();
  }

  resume() {
    if (!this.synth || this.status !== 'paused') return;
    this.synth.resume();
    this.status = 'playing';
    this.emit();
  }

  stop() {
    this.generation++;
    if (this.synth) this.synth.cancel();
    this.status = 'idle';
    this.sentenceIndex = 0;
    this.emit();
  }

  next() {
    if (!this.synth || this.sentences.length === 0) return;
    if (this.sentenceIndex + 1 < this.sentences.length) {
      this.sentenceIndex++;
      if (this.status === 'playing') {
        this.speakCurrent();
      } else {
        this.emit();
      }
    }
  }

  prev() {
    if (!this.synth || this.sentences.length === 0) return;
    if (this.sentenceIndex > 0) {
      this.sentenceIndex--;
      if (this.status === 'playing') {
        this.speakCurrent();
      } else {
        this.emit();
      }
    }
  }

  setRate(rate: number) {
    const clamped = Math.max(0.7, Math.min(2.0, +rate.toFixed(2)));
    this.rate = clamped;
    if (this.status === 'playing') {
      this.speakCurrent();
    } else {
      this.emit();
    }
  }

  setVoice(voiceURI: string | null) {
    this.voiceURI = voiceURI;
    if (this.status === 'playing') {
      this.speakCurrent();
    } else {
      this.emit();
    }
  }
}
