import { openSignInDialog } from '../account/sign-in-dialog.js';
import { ApiError, apiJson, LOGGED_IN_EVENT, LOGGED_OUT_EVENT } from '../api.js';
import { button, element, labelled, openDialog, select } from '../dom.js';
import { Autosave, SaveRefused } from './autosave.js';
import { renderLegends } from './legend-view.js';
import { openShareDialog, storyPageUrl } from './share-dialog.js';
import { atSunHour, fromUtcInput, sunHour, toUtcInput } from './slide-time.js';
import { DocumentHistory, duplicateSlide, moveSlide, newSlide } from './story-document.js';
import { StoryImages } from './story-images.js';
import { StoryScene } from './story-scene.js';
import { openStyleDialog } from './style-dialog.js';
import { TextEditor } from './text-editor.js';

const COORDINATES = /^\s*(-?\d+(?:\.\d+)?)\s*[,\s]\s*(-?\d+(?:\.\d+)?)\s*$/;
const PLACE_HEIGHT_METRES = 2000;
const TRANSITIONS = [['fly', 'Fly'], ['fade', 'Fade'], ['cut', 'Cut']];
const TERRAINS = [['flat', 'None'], ['global', 'Global terrain']];
const STYLE_TYPES = { imagery: ['none', 'solid'], voxels: ['none', 'graduated'] };
const WITHOUT_STYLE = new Set(['czml', 'kml', 'geojson', 'terrain']);

export class StoryEditor {
  constructor(root, story, assets, { onClose }) {
    this.root = root;
    this.story = story;
    this.storyUrl = `/api/v1/stories/${story.id}`;
    this.assets = assets;
    this.onClose = onClose;
    this.updatedAt = story.updated_at;
    const { title, description, slides } = story;
    this.history = new DocumentHistory({ title, description, slides });
    this.selectedId = slides[0]?.id ?? null;
    this.images = new StoryImages(this.storyUrl);
    this.autosave = new Autosave({
      save: (document) => this.save(document),
      onStatus: (text, { isProblem = false } = {}) => this.showStatus(text, isProblem),
    });
    this.build();
    this.scene = new StoryScene(this.globe, { onProblem: (text) => this.showProblem(text) });
    this.render();
    this.showSelectedSlide();
  }

  get document() {
    return this.history.current;
  }

  get slideIndex() {
    return this.document.slides.findIndex((slide) => slide.id === this.selectedId);
  }

  get slide() {
    return this.document.slides[this.slideIndex];
  }

  build() {
    this.titleInput = element('input', {
      className: 'input story-title', maxLength: 200, 'aria-label': 'Story title',
      on: { input: () => this.change({ title: this.titleInput.value }, { mergeKey: 'story-title' }) },
    });
    this.status = element('span', { className: 'save-status', role: 'status' }, ['Saved']);
    this.undoButton = button('Undo', () => this.step('undo'));
    this.redoButton = button('Redo', () => this.step('redo'));
    this.problem = element('p', { className: 'problem editor-problem', role: 'alert', hidden: true });
    this.slideList = element('ol', { className: 'slide-buttons' });
    this.slideActions = element('div', { className: 'button-row' });
    this.panel = element('section', { className: 'slide-panel', 'aria-label': 'Slide' });
    this.globe = element('div', { className: 'editor-globe' });
    this.legends = element('div', { className: 'legends', hidden: true });
    this.root.replaceChildren(element('div', { className: 'story-editor' }, [
      element('header', { className: 'editor-header' }, [
        button('Stories', () => this.close(), { 'aria-label': 'Back to stories' }),
        this.titleInput,
        this.status,
        this.undoButton,
        this.redoButton,
        button('Share', () => this.share()),
        button('Present', () => this.present(), { className: 'button primary' }),
      ]),
      this.problem,
      element('nav', { className: 'slide-nav', 'aria-label': 'Slides' }, [
        button('New slide', () => this.addSlide(), { className: 'button primary' }),
        this.slideList,
        this.slideActions,
      ]),
      element('div', { className: 'editor-map' }, [this.mapToolbar(), this.globe, this.legends]),
      this.panel,
    ]));
    this.onKeyDown = (event) => this.handleKey(event);
    this.onBeforeUnload = (event) => { if (this.autosave.hasUnsavedChanges) event.preventDefault(); };
    document.addEventListener('keydown', this.onKeyDown);
    window.addEventListener('beforeunload', this.onBeforeUnload);
    this.onLoggedOut = () => openSignInDialog({ notice: 'Your session ended. Log in to keep editing.' });
    this.onLoggedIn = () => this.autosave.flush();
    window.addEventListener(LOGGED_OUT_EVENT, this.onLoggedOut);
    window.addEventListener(LOGGED_IN_EVENT, this.onLoggedIn);
  }

  mapToolbar() {
    const place = element('input', { className: 'input', type: 'search', placeholder: 'Place, or latitude, longitude', 'aria-label': 'Go to a place' });
    this.captureButton = button('Capture view', () => this.captureView(), { className: 'button primary' });
    this.savedViewButton = button('Saved view', () => this.scene.moveTo(this.slide, 'fly'));
    return element('div', { className: 'map-toolbar' }, [
      this.captureButton,
      this.savedViewButton,
      element('form', { role: 'search', on: { submit: (event) => { event.preventDefault(); this.goTo(place.value); } } }, [
        place, element('button', { className: 'button' }, ['Go']),
      ]),
    ]);
  }

  async goTo(text) {
    const coordinates = COORDINATES.exec(text);
    if (coordinates) {
      const [latitude, longitude] = coordinates.slice(1).map(Number);
      if (Math.abs(latitude) <= 90 && Math.abs(longitude) <= 180) {
        await this.scene.moveTo({
          camera: { longitude, latitude, height: PLACE_HEIGHT_METRES, heading: 0, pitch: -90, roll: 0 },
          transition_seconds: 2,
        }, 'fly');
        return;
      }
    }
    try {
      const { features } = await apiJson(`/v1/geocode/search?text=${encodeURIComponent(text)}`);
      if (features.length) this.scene.flyToPlace(features[0]);
      else this.showProblem(`No place was found for "${text}"`);
    } catch (error) {
      this.showProblem(error.message);
    }
  }

  handleKey(event) {
    if (!(event.ctrlKey || event.metaKey) || event.altKey || document.querySelector('dialog[open]')) return;
    const key = event.key.toLowerCase();
    const isRedo = (key === 'z' && event.shiftKey) || key === 'y';
    if (key !== 'z' && !isRedo) return;
    event.preventDefault();
    this.step(isRedo ? 'redo' : 'undo');
  }

  step(direction) {
    if (!this.history[direction]()) return;
    this.autosave.change(this.document);
    if (!this.slide) this.selectedId = this.document.slides[0]?.id ?? null;
    this.render();
    this.showSelectedSlide();
  }

  change(changes, { mergeKey } = {}) {
    this.history.record({ ...this.document, ...changes }, { mergeKey });
    this.autosave.change(this.document);
    this.renderHistoryButtons();
  }

  changeSlide(changes, { mergeKey } = {}) {
    const slides = this.document.slides.with(this.slideIndex, { ...this.slide, ...changes });
    this.change({ slides }, { mergeKey: mergeKey && `${this.selectedId}:${mergeKey}` });
  }

  async save(document) {
    try {
      const saved = await apiJson(this.storyUrl, {
        method: 'PUT', body: { ...document, expected_updated_at: this.updatedAt },
      });
      this.updatedAt = saved.updated_at;
    } catch (error) {
      if (!(error instanceof ApiError) || error.status >= 500) throw error;
      const reasons = {
        401: 'your session ended',
        409: 'the story was changed in another window. Reload the page to get that version',
      };
      throw new SaveRefused(reasons[error.status] ?? error.message);
    }
  }

  showStatus(text, isProblem) {
    this.status.textContent = text;
    this.status.classList.toggle('is-problem', isProblem);
  }

  showProblem(text) {
    this.problem.textContent = text;
    this.problem.hidden = false;
    clearTimeout(this.problemTimer);
    this.problemTimer = setTimeout(() => { this.problem.hidden = true; }, 8000);
  }

  addSlide() {
    const slide = newSlide({ camera: this.scene.capturedView(), previous: this.slide });
    this.change({ slides: this.document.slides.toSpliced(this.slideIndex + 1, 0, slide) });
    this.select(slide.id);
    this.panel.querySelector('input').focus();
  }

  select(slideId) {
    this.selectedId = slideId;
    this.render();
    this.showSelectedSlide();
  }

  showSelectedSlide() {
    if (this.slide) this.scene.showSlide(this.slide, this.assets, { transition: 'cut' });
  }

  refreshMap() {
    this.scene.showLayers(this.slide, this.assets);
    renderLegends(this.legends, this.slide);
  }

  captureView() {
    this.changeSlide({ camera: this.scene.capturedView() });
    this.captureButton.textContent = 'View captured';
    setTimeout(() => { this.captureButton.textContent = 'Capture view'; }, 1500);
  }

  render() {
    if (document.activeElement !== this.titleInput) this.titleInput.value = this.document.title;
    this.renderHistoryButtons();
    this.renderSlideList();
    this.renderPanel();
    this.captureButton.disabled = !this.slide;
    this.savedViewButton.disabled = !this.slide;
  }

  renderHistoryButtons() {
    this.undoButton.disabled = this.history.past.length === 0;
    this.redoButton.disabled = this.history.future.length === 0;
  }

  renderSlideList() {
    const { slides } = this.document;
    this.slideList.replaceChildren(...slides.map((slide, index) => this.slideButton(slide, index)));
    const index = this.slideIndex;
    const move = (to) => {
      this.change({ slides: moveSlide(this.document.slides, index, to) });
      this.renderSlideList();
      this.slideList.children[to].firstChild.focus();
    };
    this.slideActions.replaceChildren(...(this.slide ? [
      button('Move up', () => move(index - 1), { className: 'button small', disabled: index === 0 }),
      button('Move down', () => move(index + 1), { className: 'button small', disabled: index === slides.length - 1 }),
      button('Duplicate', () => {
        const copies = duplicateSlide(this.document.slides, index);
        this.change({ slides: copies });
        this.select(copies[index + 1].id);
      }, { className: 'button small' }),
      button('Delete', () => {
        const left = this.document.slides.toSpliced(index, 1);
        this.change({ slides: left });
        this.select((left[index] ?? left.at(-1))?.id ?? null);
      }, { className: 'button small' }),
    ] : []));
  }

  slideButton(slide, index) {
    const isSelected = slide.id === this.selectedId;
    const choose = element('button', {
      type: 'button',
      className: `slide-button${isSelected ? ' is-selected' : ''}`,
      'aria-current': isSelected ? 'true' : undefined,
      draggable: true,
      on: {
        click: () => this.select(slide.id),
        dragstart: (event) => event.dataTransfer.setData('text/plain', String(index)),
      },
    }, [element('span', { className: 'slide-number' }, [String(index + 1)]), slide.title || 'Untitled slide']);
    return element('li', {
      on: {
        dragover: (event) => event.preventDefault(),
        drop: (event) => {
          event.preventDefault();
          const from = Number.parseInt(event.dataTransfer.getData('text/plain'), 10);
          if (!Number.isInteger(from)) return;
          this.change({ slides: moveSlide(this.document.slides, from, index) });
          this.renderSlideList();
        },
      },
    }, [choose]);
  }

  renderPanel() {
    if (!this.slide) {
      this.legends.hidden = true;
      this.panel.replaceChildren(element('p', { className: 'hint' }, ['This story has no slides. Add one to start.']));
      return;
    }
    const title = element('input', {
      className: 'input',
      maxLength: 200,
      value: this.slide.title,
      on: {
        input: () => {
          this.changeSlide({ title: title.value }, { mergeKey: 'title' });
          this.renderSlideList();
        },
      },
    });
    const text = new TextEditor({
      images: this.images,
      onChange: (blocks) => this.changeSlide({ text: blocks }, { mergeKey: 'text' }),
      onProblem: (problem) => this.showProblem(problem),
    });
    text.show(this.slide.text);
    this.layerSection = element('section');
    this.labelSection = element('section');
    this.timeSection = element('section');
    this.panel.replaceChildren(
      labelled('Slide title', title),
      element('div', { className: 'field' }, [element('span', {}, ['Text']), text.node]),
      this.layerSection,
      this.labelSection,
      this.timeSection,
      this.transitionSection(),
    );
    this.renderLayers();
    this.renderLabels();
    this.renderTime();
    renderLegends(this.legends, this.slide);
  }

  renderLayers() {
    const rows = this.slide.assets.map((slideAsset, index) => {
      const asset = this.assets.get(slideAsset.id);
      const name = asset?.name ?? 'An asset you have no access to';
      const small = (label, onClick) => button(label, onClick, { className: 'button small', 'aria-label': `${label} ${name}` });
      const remove = small('Remove', () => {
        this.changeSlide({ assets: this.slide.assets.toSpliced(index, 1) });
        this.renderLayers();
        this.refreshMap();
      });
      const actions = asset ? [
        small('Zoom to', () => this.scene.zoomTo(asset)),
        ...(WITHOUT_STYLE.has(asset.asset_type) ? [] : [small('Style', () => this.openStyle(asset))]),
        remove,
      ] : [remove];
      return element('li', {}, [element('span', { className: 'layer-name' }, [name]), element('div', { className: 'button-row' }, actions)]);
    });
    const buildings = element('input', {
      type: 'checkbox',
      checked: this.slide.buildings,
      on: { change: () => { this.changeSlide({ buildings: buildings.checked }); this.refreshMap(); } },
    });
    this.layerSection.replaceChildren(
      element('h3', {}, ['Assets on this slide']),
      element('ul', { className: 'layers' }, rows),
      button('Add asset', () => this.openAssetDialog()),
      labelled('Terrain', select(TERRAINS, this.slide.terrain, (terrain) => {
        this.changeSlide({ terrain });
        this.refreshMap();
      })),
      element('label', { className: 'check' }, [buildings, 'OpenStreetMap buildings']),
    );
  }

  openAssetDialog() {
    const used = new Set(this.slide.assets.map(({ id }) => id));
    const available = [...this.assets.values()].filter((asset) => asset.status === 'ready' && !used.has(asset.id));
    const results = element('ul', { className: 'pick-list' });
    const search = element('input', { className: 'input', type: 'search', on: { input: () => show() } });
    const show = () => {
      const words = search.value.trim().toLowerCase();
      const matching = available.filter((asset) => `${asset.name} ${asset.description}`.toLowerCase().includes(words));
      results.replaceChildren(...matching.map((asset) => element('li', {}, [
        button(asset.name, () => {
          dialog.close();
          this.changeSlide({ assets: [...this.slide.assets, { id: asset.id, style: null }] });
          this.renderLayers();
          this.refreshMap();
          this.scene.zoomTo(asset);
        }),
        element('span', { className: 'hint' }, [asset.asset_type]),
      ])));
      if (!matching.length) results.append(element('li', { className: 'hint' }, ['No assets match.']));
    };
    show();
    const dialog = openDialog('Add asset', [labelled('Search', search), results]);
    search.focus();
  }

  async openStyle(asset) {
    const layer = await this.scene.layer(asset);
    const index = this.slide.assets.findIndex(({ id }) => id === asset.id);
    openStyleDialog({
      name: asset.name,
      style: this.slide.assets[index].style,
      properties: layer?.properties?.() ?? new Map(),
      typeNames: STYLE_TYPES[asset.asset_type] ?? ['none', 'solid', 'graduated', 'categorized'],
      onChange: (style) => {
        this.changeSlide({ assets: this.slide.assets.with(index, { id: asset.id, style }) }, { mergeKey: `style-${asset.id}` });
        this.refreshMap();
      },
    });
  }

  renderLabels() {
    const { annotations } = this.slide;
    const rows = annotations.map((annotation, index) => {
      const text = element('input', {
        className: 'input',
        value: annotation.text,
        'aria-label': `Label ${index + 1}`,
        on: {
          input: () => {
            const changed = this.slide.annotations.with(index, { ...this.slide.annotations[index], text: text.value });
            this.changeSlide({ annotations: changed }, { mergeKey: `label-${index}` });
            this.scene.showLabels(changed);
          },
        },
      });
      const remove = button('Remove', () => {
        const left = this.slide.annotations.toSpliced(index, 1);
        this.changeSlide({ annotations: left });
        this.scene.showLabels(left);
        this.renderLabels();
      }, { className: 'button small', 'aria-label': `Remove label ${index + 1}` });
      return element('li', { className: 'label-row' }, [text, remove]);
    });
    const add = button('Add label', () => {
      add.textContent = 'Click the map';
      this.scene.onClick((position) => {
        const place = this.scene.placeAt(position);
        if (place) this.addLabel(place);
      });
    });
    const addAtCentre = button('Add at map centre', () => {
      const { clientWidth, clientHeight } = this.scene.widget.canvas;
      const place = this.scene.placeAt({ x: clientWidth / 2, y: clientHeight / 2 });
      if (place) this.addLabel(place);
      else this.showProblem('The middle of the map shows no ground');
    });
    this.labelSection.replaceChildren(
      element('h3', {}, ['Labels']),
      element('ul', { className: 'layers' }, rows),
      element('div', { className: 'button-row' }, [add, addAtCentre]),
    );
  }

  addLabel(place) {
    this.scene.onClick(() => {});
    const annotations = [...this.slide.annotations, { text: 'Label', ...place }];
    this.changeSlide({ annotations });
    this.scene.showLabels(annotations);
    this.renderLabels();
    const text = [...this.labelSection.querySelectorAll('input')].at(-1);
    text.focus();
    text.select();
  }

  setTime(time, { mergeKey } = {}) {
    this.changeSlide({ time }, { mergeKey });
    this.refreshMap();
  }

  renderTime() {
    const { time, camera } = this.slide;
    const enabled = element('input', {
      type: 'checkbox',
      checked: time !== null,
      on: {
        change: () => {
          const noon = { start: new Date(Date.UTC(new Date().getUTCFullYear(), 5, 21, 12)).toISOString(), stop: null };
          this.setTime(enabled.checked ? atSunHour(noon, camera.longitude, 12) : null);
          this.renderTime();
        },
      },
    });
    const content = [element('h3', {}, ['Date and time']), element('label', { className: 'check' }, [enabled, 'Light the scene for a date and time'])];
    if (time) {
      const hour = element('input', {
        type: 'range',
        min: '0',
        max: '23.75',
        step: '0.25',
        value: String(sunHour(time.start, camera.longitude)),
        on: {
          input: () => {
            const moved = atSunHour(this.slide.time, this.slide.camera.longitude, hour.valueAsNumber);
            this.setTime(moved, { mergeKey: 'hour' });
            start.value = toUtcInput(moved.start);
            stop.value = toUtcInput(moved.stop);
          },
        },
      });
      const start = element('input', {
        className: 'input',
        type: 'datetime-local',
        value: toUtcInput(time.start),
        on: { change: () => { if (start.value) this.setTimeRange({ start: fromUtcInput(start.value) }); } },
      });
      const stop = element('input', {
        className: 'input',
        type: 'datetime-local',
        value: toUtcInput(time.stop),
        on: { change: () => this.setTimeRange({ stop: fromUtcInput(stop.value) }) },
      });
      content.push(
        labelled('Time of day by the sun, midnight to midnight', hour),
        labelled('Start (UTC)', start),
        labelled('Play until (UTC, optional)', stop),
      );
    }
    this.timeSection.replaceChildren(...content);
  }

  setTimeRange(changes) {
    const time = { ...this.slide.time, ...changes };
    if (time.stop && new Date(time.stop) <= new Date(time.start)) {
      this.showProblem('The end has to be after the start');
      return;
    }
    this.setTime(time);
  }

  transitionSection() {
    const seconds = (name, minimum, maximum) => {
      const input = element('input', {
        className: 'input',
        type: 'number',
        min: String(minimum),
        max: String(maximum),
        step: '0.5',
        value: String(this.slide[name]),
        on: {
          input: () => {
            if (input.value !== '' && input.checkValidity()) this.changeSlide({ [name]: input.valueAsNumber }, { mergeKey: name });
          },
        },
      });
      return input;
    };
    return element('section', {}, [
      element('h3', {}, ['Presenting']),
      labelled('Move to this slide', select(TRANSITIONS, this.slide.transition, (transition) => this.changeSlide({ transition }))),
      element('div', { className: 'field-pair' }, [
        labelled('Flight seconds', seconds('transition_seconds', 0, 60)),
        labelled('Seconds on this slide', seconds('duration_seconds', 1, 3600)),
      ]),
    ]);
  }

  async share() {
    await this.autosave.flush();
    openShareDialog({
      story: { ...this.document, share_token: this.story.share_token },
      assets: this.assets,
      setSharing: async (isPublic) => {
        await this.autosave.flush();
        const saved = await apiJson(this.storyUrl, { method: 'PUT', body: { is_public: isPublic } });
        this.updatedAt = saved.updated_at;
        this.story.share_token = saved.share_token;
        return saved.share_token;
      },
    });
  }

  async present() {
    // browsers block a window opened after waiting for the save
    const page = window.open('about:blank', '_blank');
    await this.autosave.flush();
    const { share_token: share, id } = this.story;
    page.location = storyPageUrl({ ...(share ? { share } : { id }), slide: String(this.slideIndex + 1) });
  }

  async close() {
    await this.autosave.flush();
    if (this.autosave.hasUnsavedChanges && !window.confirm('The last changes are not saved. Leave anyway?')) return;
    this.onClose();
  }

  destroy() {
    clearTimeout(this.problemTimer);
    clearTimeout(this.autosave.timer);
    document.removeEventListener('keydown', this.onKeyDown);
    window.removeEventListener('beforeunload', this.onBeforeUnload);
    window.removeEventListener(LOGGED_OUT_EVENT, this.onLoggedOut);
    window.removeEventListener(LOGGED_IN_EVENT, this.onLoggedIn);
    this.scene.destroy();
  }
}
