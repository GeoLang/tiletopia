import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { Autosave, SaveRefused } from '../../src/story/autosave.js';
import { atSunHour, sunHour } from '../../src/story/slide-time.js';
import { DocumentHistory, duplicateSlide, moveSlide } from '../../src/story/story-document.js';

describe('undo history', () => {
  it('undoes typing in one field as one step and other changes one by one', () => {
    const history = new DocumentHistory('start');
    history.record('H', { mergeKey: 'title', now: 0 });
    history.record('Ha', { mergeKey: 'title', now: 500 });
    history.record('Ha + slide', { now: 600 });
    history.record('Har', { mergeKey: 'title', now: 700 });
    history.record('Harb', { mergeKey: 'title', now: 9000 });

    const undone = [];
    while (history.undo()) undone.push(history.current);
    expect(undone).toEqual(['Har', 'Ha + slide', 'Ha', 'start']);
    history.redo();
    history.record('other');
    expect(history.redo()).toBe(false);
  });
});

describe('slides', () => {
  const slides = [{ id: 'a' }, { id: 'b' }, { id: 'c' }];

  it('moves a slide and leaves the list alone past its ends', () => {
    expect(moveSlide(slides, 0, 2).map(({ id }) => id)).toEqual(['b', 'c', 'a']);
    expect(moveSlide(slides, 0, -1)).toBe(slides);
    expect(moveSlide(slides, 2, 3)).toBe(slides);
  });

  it('puts a copy with an id of its own after the slide', () => {
    const copies = duplicateSlide([{ id: 'a', assets: [{ id: 'x' }] }], 0);
    expect(copies).toHaveLength(2);
    expect(copies[1].id).not.toBe('a');
    expect(copies[1].assets).toEqual([{ id: 'x' }]);
    expect(copies[1].assets[0]).not.toBe(copies[0].assets[0]);
  });
});

describe('sun time', () => {
  it('moves the start within its day and keeps the length', () => {
    const toronto = -79.5;
    const time = { start: '2026-06-21T17:18:00.000Z', stop: '2026-06-21T18:18:00.000Z' };
    expect(sunHour(time.start, toronto)).toBeCloseTo(12, 5);
    const moved = atSunHour(time, toronto, 18);
    expect(sunHour(moved.start, toronto)).toBeCloseTo(18, 5);
    expect(new Date(moved.stop) - new Date(moved.start)).toBe(3_600_000);
  });
});

describe('autosave', () => {
  beforeEach(() => vi.useFakeTimers());
  afterEach(() => vi.useRealTimers());

  function recording(save) {
    const statuses = [];
    return { statuses, autosave: new Autosave({ save, onStatus: (text) => statuses.push(text) }) };
  }

  it('saves the last of several quick changes once', async () => {
    const save = vi.fn().mockResolvedValue();
    const { autosave, statuses } = recording(save);
    autosave.change('a');
    autosave.change('ab');
    await vi.runAllTimersAsync();
    expect(save.mock.calls).toEqual([['ab']]);
    expect(statuses.at(-1)).toBe('Saved');
    expect(autosave.hasUnsavedChanges).toBe(false);
  });

  it('never runs two saves at once', async () => {
    const running = [];
    const save = vi.fn(() => new Promise((resolve) => { running.push(resolve); }));
    const { autosave } = recording(save);
    autosave.change('first');
    const firstFlush = autosave.flush();
    await vi.advanceTimersByTimeAsync(0);
    autosave.change('second');
    const secondFlush = autosave.flush();
    await vi.advanceTimersByTimeAsync(10_000);
    expect(save).toHaveBeenCalledTimes(1);
    running[0]();
    await vi.advanceTimersByTimeAsync(0);
    expect(save.mock.calls).toEqual([['first'], ['second']]);
    running[1]();
    await Promise.all([firstFlush, secondFlush]);
    expect(autosave.hasUnsavedChanges).toBe(false);
  });

  it('tries again after a failure and not after a refusal', async () => {
    const save = vi.fn().mockRejectedValueOnce(new Error('offline')).mockResolvedValue();
    const failing = recording(save);
    failing.autosave.change('kept');
    await vi.runAllTimersAsync();
    expect(save.mock.calls).toEqual([['kept'], ['kept']]);

    const refusing = vi.fn().mockRejectedValue(new SaveRefused('changed elsewhere'));
    const refused = recording(refusing);
    refused.autosave.change('kept');
    await vi.runAllTimersAsync();
    expect(refusing).toHaveBeenCalledTimes(1);
    expect(refused.autosave.hasUnsavedChanges).toBe(true);
    expect(refused.statuses.at(-1)).toBe('Not saved: changed elsewhere');
  });
});
