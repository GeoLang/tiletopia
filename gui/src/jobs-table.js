import { apiJson } from './api.js';
import { button, element, formatDate, table } from './dom.js';

const BADGES = {
  done: 'badge-success',
  ready: 'badge-success',
  running: 'badge-warning',
  tiling: 'badge-warning',
  failed: 'badge-critical',
  error: 'badge-critical',
};

export function statusBadge(status) {
  return element('span', { className: `badge ${BADGES[status] ?? ''}` }, [status]);
}

export function isUnfinished({ status }) {
  return status === 'queued' || status === 'running';
}

function progressCell({ progress, status }) {
  if (status !== 'running') return status === 'done' ? '100%' : '';
  const percent = Math.round(progress * 100);
  return element('span', { className: 'job-progress' }, [
    element('progress', { max: 100, value: percent, 'aria-label': 'Progress' }), `${percent}%`,
  ]);
}

function cancelButton(job, refresh) {
  const cancel = button('Cancel', async () => {
    cancel.disabled = true;
    cancel.textContent = 'Cancelling';
    try {
      await apiJson(`/api/v1/jobs/${job.id}/cancel`, { method: 'POST' });
    } catch (error) {
      // 409 is a job that ended before the click
      if (error.status !== 409) throw error;
    }
    await refresh();
  }, { className: 'button small', 'aria-label': 'Cancel this job' });
  return cancel;
}

export function jobsTable(jobs, assetNames, refresh) {
  return table('Jobs', ['Asset', 'Status', 'Progress', 'Queued', 'Finished', 'Error', ''], jobs.map((job) => [
    element('a', { href: `#/assets/${job.asset_id}` }, [assetNames.get(job.asset_id) ?? job.asset_id]),
    statusBadge(job.status),
    progressCell(job),
    formatDate(job.created_at),
    formatDate(job.completed_at),
    element('span', { className: 'job-error' }, [job.error ?? '']),
    isUnfinished(job) ? cancelButton(job, refresh) : '',
  ]));
}
