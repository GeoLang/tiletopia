import { apiJson, signedInClaims } from './api.js';
import { button, element, formatDate } from './dom.js';
import { newSlide } from './story/story-document.js';
import { storyPageUrl } from './story/share-dialog.js';
import { StoryEditor } from './story/story-editor.js';

const STORIES_URL = '/api/v1/stories';
const WORLD_VIEW = { longitude: 0, latitude: 20, height: 20_000_000, heading: 0, pitch: -90, roll: 0 };

function mayWrite(story, claims) {
  return claims.role === 'admin' || (claims.role === 'editor' && story.author_id === claims.sub);
}

function storyCard(story, claims, refresh) {
  const address = storyPageUrl(story.share_token ? { share: story.share_token } : { id: story.id });
  const actions = [element('a', { className: 'button', href: address, target: '_blank', rel: 'noopener' }, ['Present'])];
  if (mayWrite(story, claims)) {
    actions.unshift(element('a', { className: 'button primary', href: `#/stories/${story.id}` }, ['Edit']));
    actions.push(button('Delete', async () => {
      if (!window.confirm(`Delete the story "${story.title}"?`)) return;
      await apiJson(`${STORIES_URL}/${story.id}`, { method: 'DELETE' });
      await refresh();
    }, { 'aria-label': `Delete ${story.title}` }));
  }
  const count = story.slides.length === 1 ? '1 slide' : `${story.slides.length} slides`;
  return element('article', { className: 'story-card' }, [
    element('h3', {}, [story.title || 'Untitled story']),
    element('p', { className: 'meta' }, [`${count}, ${story.is_public ? 'shared' : 'private'}, changed ${formatDate(story.updated_at)}`]),
    ...(story.description ? [element('p', {}, [story.description])] : []),
    element('div', { className: 'button-row' }, actions),
  ]);
}

async function showList(root) {
  const claims = signedInClaims();
  if (!claims) {
    root.replaceChildren(element('div', { className: 'feature-panel' }, [element('h2', {}, ['Stories']), element('p', {}, ['Log in to see stories.'])]));
    return;
  }
  const stories = await apiJson(STORIES_URL);
  const create = button('New story', async () => {
    const story = await apiJson(STORIES_URL, {
      method: 'POST', body: { title: 'Untitled story', slides: [newSlide({ camera: WORLD_VIEW })] },
    });
    window.location.hash = `#/stories/${story.id}`;
  }, { className: 'button primary' });
  root.replaceChildren(element('div', { className: 'feature-panel' }, [
    element('div', { className: 'page-heading' }, [element('h2', {}, ['Stories']), ...(claims.role === 'viewer' ? [] : [create])]),
    ...stories.map((story) => storyCard(story, claims, () => showList(root))),
    ...(stories.length ? [] : [element('p', { className: 'hint' }, ['No stories yet.'])]),
  ]));
}

export async function showStories(root, storyId) {
  if (!storyId) {
    await showList(root);
    return undefined;
  }
  const [story, assets] = await Promise.all([apiJson(`${STORIES_URL}/${storyId}`), apiJson('/api/v1/assets')]);
  const editor = new StoryEditor(root, story, new Map(assets.map((asset) => [asset.id, asset])), {
    onClose: () => { window.location.hash = '#/stories'; },
  });
  return () => editor.destroy();
}
