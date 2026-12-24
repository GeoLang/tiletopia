import { apiJson } from '../api.js';
import { copyField } from '../copy-field.js';
import { element, openDialog } from '../dom.js';

export function storyPageUrl(parameters) {
  const url = new URL('story.html', document.baseURI);
  url.hash = '';
  url.search = new URLSearchParams(parameters);
  return url.href;
}

function embedCode(address, title) {
  const frame = element('iframe', { src: address, title, width: '800', height: '500', loading: 'lazy' });
  frame.setAttribute('allow', 'fullscreen');
  frame.setAttribute('style', 'border:0');
  return frame.outerHTML;
}

async function missingAssetNames(shareToken, story, assets) {
  const shared = await apiJson(`/api/v1/stories/share/${shareToken}`);
  const visible = new Set(shared.assets.map(({ id }) => id));
  const used = new Set(story.slides.flatMap((slide) => slide.assets.map(({ id }) => id)));
  return [...used].filter((id) => !visible.has(id)).map((id) => assets.get(id)?.name ?? id);
}

export function openShareDialog({ story, assets, setSharing }) {
  const body = element('div', { className: 'share' });
  const problem = element('p', { className: 'problem', role: 'alert' });

  const render = async (shareToken) => {
    const sharing = element('input', {
      type: 'checkbox',
      checked: Boolean(shareToken),
      on: {
        change: async () => {
          problem.textContent = '';
          try {
            await render(await setSharing(sharing.checked));
          } catch (error) {
            problem.textContent = error.message;
            sharing.checked = !sharing.checked;
          }
        },
      },
    });
    const toggle = element('label', { className: 'check' }, [sharing, 'Share this story']);
    if (!shareToken) {
      body.replaceChildren(toggle, element('p', { className: 'hint' }, [
        'Anyone with the link can view the story and the assets on its slides. People signed in to this server see it in their list of stories.',
      ]));
      return;
    }
    const links = element('div');
    const plays = element('input', { type: 'checkbox', on: { change: () => showLinks() } });
    const showLinks = () => {
      const address = storyPageUrl({ share: shareToken, ...(plays.checked && { play: '1' }) });
      links.replaceChildren(copyField('Link', address), copyField('Embed code', embedCode(address, story.title), 'textarea'));
    };
    showLinks();
    body.replaceChildren(
      toggle,
      element('p', { className: 'hint' }, ['Turning sharing off ends this link. Sharing again makes a new one.']),
      element('label', { className: 'check' }, [plays, 'Play the slides without a click']),
      links,
    );
    const missing = await missingAssetNames(shareToken, story, assets);
    if (missing.length) {
      body.append(element('p', { className: 'problem' }, [
        `Visitors do not see ${missing.join(', ')}, because the author of the story has no access to it.`,
      ]));
    }
  };

  render(story.share_token);
  openDialog('Share', [body, problem]);
}
