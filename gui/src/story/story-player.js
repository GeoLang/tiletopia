import { button, element, table } from '../dom.js';
import { renderLegends } from './legend-view.js';
import { StoryScene } from './story-scene.js';
import { renderTextBlocks } from './text-blocks.js';

export class StoryPlayer {
  constructor(root, { story, imageUrl, firstSlide, plays }) {
    this.story = story;
    this.imageUrl = imageUrl;
    this.assets = new Map(story.assets.map((asset) => [asset.id, asset]));
    this.index = 0;
    this.playing = plays;
    this.timer = null;
    this.build(root);
    this.scene = new StoryScene(this.globe, { onProblem: (text) => this.showProblem(text) });
    this.scene.onClick((position) => this.showFeature(this.scene.featureAt(position)));
    document.addEventListener('keydown', (event) => this.handleKey(event));
    document.addEventListener('fullscreenchange', () => this.renderControls());
    if (story.slides.length) this.goTo(Math.min(Math.max(firstSlide, 0), story.slides.length - 1), { transition: 'cut' });
    else this.showProblem('This story has no slides.');
  }

  build(root) {
    this.globe = element('div', { className: 'player-globe' });
    this.text = element('section', { className: 'player-text', 'aria-label': 'Slide text', 'aria-live': 'polite', tabIndex: 0 });
    this.legends = element('div', { className: 'legends', hidden: true });
    this.feature = element('section', { className: 'player-feature', 'aria-label': 'Selected feature', hidden: true });
    this.problem = element('p', { className: 'problem player-problem', role: 'alert', hidden: true });
    this.previousButton = button('Previous', () => this.goTo(this.index - 1));
    this.playButton = button('Play', () => this.setPlaying(!this.playing));
    this.nextButton = button('Next', () => this.goTo(this.index + 1));
    this.progress = element('span', { className: 'player-progress' });
    this.textButton = button('Hide text', () => {
      this.isTextHidden = !this.isTextHidden;
      this.renderControls();
    });
    this.fullscreenButton = button('Full screen', () => this.toggleFullscreen());
    root.replaceChildren(
      this.globe,
      element('h1', { className: 'visually-hidden' }, [this.story.title]),
      this.text,
      this.legends,
      this.feature,
      this.problem,
      element('nav', { className: 'player-controls', 'aria-label': 'Slides' }, [
        this.previousButton, this.playButton, this.nextButton, this.progress, this.textButton,
        // iphones have no full screen for pages
        ...(document.fullscreenEnabled ? [this.fullscreenButton] : []),
      ]),
    );
  }

  async goTo(index, { transition } = {}) {
    const slide = this.story.slides[index];
    if (!slide) return;
    clearTimeout(this.timer);
    this.index = index;
    this.showFeature(null);
    this.text.replaceChildren(
      ...(slide.title ? [element('h2', {}, [slide.title])] : []),
      renderTextBlocks(slide.text, this.imageUrl),
    );
    this.text.scrollTop = 0;
    this.hasText = this.text.childNodes.length > 0;
    renderLegends(this.legends, slide);
    this.renderControls();
    await this.scene.showSlide(slide, this.assets, { transition });
    if (this.index === index) this.scheduleNext();
  }

  scheduleNext() {
    clearTimeout(this.timer);
    if (!this.playing) return;
    this.timer = setTimeout(() => {
      if (this.index + 1 < this.story.slides.length) this.goTo(this.index + 1);
      else this.setPlaying(false);
    }, this.story.slides[this.index].duration_seconds * 1000);
  }

  setPlaying(playing) {
    this.playing = playing;
    if (playing && this.index === this.story.slides.length - 1) this.goTo(0);
    else this.scheduleNext();
    this.renderControls();
  }

  renderControls() {
    const count = this.story.slides.length;
    this.previousButton.disabled = this.index === 0;
    this.nextButton.disabled = this.index >= count - 1;
    this.playButton.textContent = this.playing ? 'Pause' : 'Play';
    this.progress.textContent = `${count ? this.index + 1 : 0} of ${count}`;
    this.text.hidden = !this.hasText || this.isTextHidden === true;
    this.textButton.disabled = !this.hasText;
    this.textButton.textContent = this.isTextHidden ? 'Show text' : 'Hide text';
    this.fullscreenButton.textContent = document.fullscreenElement ? 'Leave full screen' : 'Full screen';
  }

  async toggleFullscreen() {
    try {
      if (document.fullscreenElement) await document.exitFullscreen();
      else await document.documentElement.requestFullscreen();
    } catch (error) {
      this.showProblem(`Full screen is not available: ${error.message}`);
    }
  }

  handleKey(event) {
    if (event.ctrlKey || event.metaKey || event.altKey) return;
    const isOnControl = event.target instanceof Element && event.target.closest('button, a') !== null;
    const actions = {
      ArrowRight: () => this.goTo(this.index + 1),
      ArrowLeft: () => this.goTo(this.index - 1),
      PageDown: () => this.goTo(this.index + 1),
      PageUp: () => this.goTo(this.index - 1),
      Home: () => this.goTo(0),
      End: () => this.goTo(this.story.slides.length - 1),
      f: () => this.toggleFullscreen(),
      Escape: () => this.showFeature(null),
      ...(isOnControl ? {} : { ' ': () => this.setPlaying(!this.playing) }),
    };
    if (!actions[event.key]) return;
    event.preventDefault();
    actions[event.key]();
  }

  showFeature(feature) {
    this.feature.hidden = !feature;
    if (!feature) return;
    this.feature.replaceChildren(
      element('header', {}, [element('h2', {}, [feature.title]), button('Close', () => this.showFeature(null))]),
      table(feature.title, ['Property', 'Value'], feature.rows),
    );
  }

  showProblem(text) {
    this.problem.textContent = text;
    this.problem.hidden = false;
  }
}
