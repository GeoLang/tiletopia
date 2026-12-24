import 'cesium/Build/Cesium/Widgets/widgets.css';
import '../style.css';
import { apiJson, storedToken } from '../api.js';
import { element } from '../dom.js';
import { StoryImages } from './story-images.js';
import { StoryPlayer } from './story-player.js';

async function loadStory(parameters) {
  const share = parameters.get('share');
  if (share) {
    const storyUrl = `/api/v1/stories/share/${encodeURIComponent(share)}`;
    // no login token goes with a shared story, so its author sees what a visitor sees
    const response = await fetch(storyUrl);
    if (response.status === 404) throw new Error('This story is not shared, or the link is incomplete.');
    if (!response.ok) throw new Error(`The story did not load, the server answered ${response.status}.`);
    return { story: await response.json(), imageUrl: async (id) => `${storyUrl}/images/${id}` };
  }
  const id = parameters.get('id');
  if (!id) throw new Error('This link names no story.');
  if (!storedToken()) throw new Error('This story is private. Log in to the dashboard to present it.');
  const storyUrl = `/api/v1/stories/${encodeURIComponent(id)}`;
  const images = new StoryImages(storyUrl);
  return { story: await apiJson(`${storyUrl}/presentation`), imageUrl: (imageId) => images.url(imageId) };
}

const root = document.getElementById('story');
const parameters = new URLSearchParams(window.location.search);
try {
  const { story, imageUrl } = await loadStory(parameters);
  document.title = story.title;
  new StoryPlayer(root, {
    story,
    imageUrl,
    firstSlide: Number(parameters.get('slide') ?? 1) - 1,
    plays: parameters.has('play'),
  });
} catch (error) {
  root.replaceChildren(element('p', { className: 'story-unavailable', role: 'alert' }, [error.message]));
}
