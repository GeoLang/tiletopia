const MERGE_WINDOW_MILLISECONDS = 2000;
const MOST_UNDO_STEPS = 200;

export function newSlide({ camera, previous }) {
  return {
    id: crypto.randomUUID(),
    title: '',
    text: [],
    camera,
    assets: structuredClone(previous?.assets ?? []),
    terrain: previous?.terrain ?? 'flat',
    buildings: previous?.buildings ?? false,
    annotations: [],
    time: null,
    duration_seconds: previous?.duration_seconds ?? 8,
    transition: previous?.transition ?? 'fly',
    transition_seconds: previous?.transition_seconds ?? 3,
  };
}

export function duplicateSlide(slides, index) {
  const copy = { ...structuredClone(slides[index]), id: crypto.randomUUID() };
  return slides.toSpliced(index + 1, 0, copy);
}

export function moveSlide(slides, from, to) {
  if (to < 0 || to >= slides.length || from === to) return slides;
  return slides.toSpliced(from, 1).toSpliced(to, 0, slides[from]);
}

export class DocumentHistory {
  constructor(document) {
    this.current = document;
    this.past = [];
    this.future = [];
    this.lastMerge = null;
  }

  // typing in one field within the merge window is one undo step
  record(document, { mergeKey = null, now = Date.now() } = {}) {
    const isSameStep = mergeKey !== null
      && this.lastMerge?.key === mergeKey
      && now - this.lastMerge.at < MERGE_WINDOW_MILLISECONDS;
    if (!isSameStep) this.past = [...this.past, this.current].slice(-MOST_UNDO_STEPS);
    this.current = document;
    this.future = [];
    this.lastMerge = { key: mergeKey, at: now };
  }

  undo() {
    if (!this.past.length) return false;
    this.future.push(this.current);
    this.current = this.past.pop();
    this.lastMerge = null;
    return true;
  }

  redo() {
    if (!this.future.length) return false;
    this.past.push(this.current);
    this.current = this.future.pop();
    this.lastMerge = null;
    return true;
  }
}
