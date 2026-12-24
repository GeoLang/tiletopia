import { apiJson, signedInClaims } from './api.js';
import { button, element, formatDate, table } from './dom.js';
import { isUnfinished, jobsTable, statusBadge } from './jobs-table.js';

const REFRESH_MILLISECONDS = 2000;

async function jobsContent(claims, refresh) {
  const assets = await apiJson('/api/v1/assets');
  if (claims.role === 'admin') {
    const jobs = await apiJson('/api/v1/admin/jobs');
    return {
      isWaiting: jobs.some(isUnfinished),
      content: jobs.length
        ? jobsTable(jobs, new Map(assets.map(({ id, name }) => [id, name])), refresh)
        : element('p', { className: 'hint' }, ['No jobs yet.']),
    };
  }
  const unfinished = assets.filter(({ status }) => status !== 'ready');
  return {
    isWaiting: unfinished.some(({ status }) => status !== 'error'),
    content: unfinished.length
      ? table('Assets that are not ready', ['Asset', 'Status', 'Added'], unfinished.map((asset) => [
        element('a', { href: `#/assets/${asset.id}` }, [asset.name]), statusBadge(asset.status), formatDate(asset.created_at),
      ]))
      : element('p', { className: 'hint' }, ['All your assets are ready.']),
  };
}

export async function showJobs(root) {
  const claims = signedInClaims();
  if (!claims) {
    root.replaceChildren(element('div', { className: 'feature-panel' }, [element('h2', {}, ['Jobs']), element('p', {}, ['Log in to see jobs.'])]));
    return undefined;
  }
  const results = element('div');
  let timer = null;
  let isShown = true;
  const refresh = async () => {
    clearTimeout(timer);
    const { content, isWaiting } = await jobsContent(claims, refresh);
    if (!isShown) return;
    results.replaceChildren(content);
    if (isWaiting) timer = setTimeout(refresh, REFRESH_MILLISECONDS);
  };
  await refresh();
  root.replaceChildren(element('div', { className: 'feature-panel wide' }, [
    element('div', { className: 'page-heading' }, [element('h2', {}, ['Jobs']), button('Refresh', refresh)]),
    results,
  ]));
  return () => {
    isShown = false;
    clearTimeout(timer);
  };
}
