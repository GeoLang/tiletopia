const SAVE_DELAY_MILLISECONDS = 1200;
const RETRY_MILLISECONDS = 5000;

export class SaveRefused extends Error {}

export class Autosave {
  constructor({ save, onStatus }) {
    this.save = save;
    this.onStatus = onStatus;
    this.unsaved = null;
    this.saving = null;
    this.timer = null;
  }

  get hasUnsavedChanges() {
    return this.unsaved !== null || this.saving !== null;
  }

  change(document) {
    this.unsaved = document;
    this.onStatus('Unsaved changes');
    this.saveAfter(SAVE_DELAY_MILLISECONDS);
  }

  saveAfter(milliseconds) {
    clearTimeout(this.timer);
    this.timer = setTimeout(() => this.flush(), milliseconds);
  }

  async flush() {
    clearTimeout(this.timer);
    await this.saving;
    // another flush that waited for the same save has started the next one
    if (this.unsaved === null) return this.saving;
    this.saving = this.saveOnce().finally(() => { this.saving = null; });
    return this.saving;
  }

  async saveOnce() {
    const document = this.unsaved;
    this.unsaved = null;
    this.onStatus('Saving');
    try {
      await this.save(document);
      if (this.unsaved === null) this.onStatus('Saved');
    } catch (error) {
      this.unsaved ??= document;
      this.onStatus(`Not saved: ${error.message}`, { isProblem: true });
      if (!(error instanceof SaveRefused)) this.saveAfter(RETRY_MILLISECONDS);
    }
  }
}
