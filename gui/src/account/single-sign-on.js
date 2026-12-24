import { apiJson, startSession } from '../api.js';

const STARTED_KEY = 'tiletopia-single-sign-on';
const VERIFIER_BYTES = 32;

export const SIGN_IN = 'sign-in';
export const CONNECT = 'connect';

function base64Url(bytes) {
  return btoa(String.fromCharCode(...bytes)).replaceAll('+', '-').replaceAll('/', '_').replaceAll('=', '');
}

export async function codeChallenge(verifier) {
  const digest = await crypto.subtle.digest('SHA-256', new TextEncoder().encode(verifier));
  return base64Url(new Uint8Array(digest));
}

export async function startSingleSignOn(startPath, purpose) {
  const verifier = base64Url(crypto.getRandomValues(new Uint8Array(VERIFIER_BYTES)));
  sessionStorage.setItem(STARTED_KEY, JSON.stringify({ verifier, purpose }));
  const parameters = new URLSearchParams({
    return_to: `${window.location.origin}${window.location.pathname}`,
    code_challenge: await codeChallenge(verifier),
  });
  window.location.assign(`${startPath}?${parameters}`);
}

export function takeStartedSignOn() {
  const started = sessionStorage.getItem(STARTED_KEY);
  sessionStorage.removeItem(STARTED_KEY);
  return started && JSON.parse(started);
}

export async function exchangeCode(code, verifier) {
  const { token } = await apiJson('/api/v1/auth/sso/exchange', { method: 'POST', body: { code, code_verifier: verifier } });
  startSession(token);
}

export function connectIdentity({ code, verifier, password }) {
  return apiJson('/api/v1/auth/sso/link', {
    method: 'POST', body: { code, code_verifier: verifier, password }, keepsToken: true,
  });
}
