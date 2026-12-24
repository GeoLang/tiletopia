const TOKEN_STORAGE_KEY = 'tiletopia-token';
const UNAUTHORIZED_STATUS = 401;
export const LOGGED_OUT_EVENT = 'tiletopia-logged-out';
export const LOGGED_IN_EVENT = 'tiletopia-logged-in';

export function storedToken() {
  return localStorage.getItem(TOKEN_STORAGE_KEY);
}

export function forgetToken() {
  localStorage.removeItem(TOKEN_STORAGE_KEY);
}

export function storeToken(token) {
  localStorage.setItem(TOKEN_STORAGE_KEY, token);
}

export function startSession(token) {
  storeToken(token);
  window.dispatchEvent(new Event(LOGGED_IN_EVENT));
}

export async function logIn(email, password) {
  const { token } = await apiJson('/api/v1/auth/login', { method: 'POST', body: { email, password }, keepsToken: true });
  startSession(token);
}

// a wrong password answers 401 too, so keepsToken asks another route whether the session ended
export async function apiFetch(url, { keepsToken = false, ...options } = {}) {
  const headers = new Headers(options.headers);
  const token = storedToken();
  if (token) headers.set('Authorization', `Bearer ${token}`);
  const res = await fetch(url, { ...options, headers });
  // an expired token is dropped so the login form comes back
  if (res.status === UNAUTHORIZED_STATUS && token) {
    if (keepsToken) apiFetch('/api/v1/users/me');
    else {
      forgetToken();
      window.dispatchEvent(new Event(LOGGED_OUT_EVENT));
    }
  }
  return res;
}

export class ApiError extends Error {
  constructor(status, { text, code } = {}) {
    super(text || `the server answered ${status}`);
    this.status = status;
    this.code = code;
  }
}

function refusal(body) {
  try {
    const { message, error, code } = JSON.parse(body);
    return { text: message ?? error, code };
  } catch {
    return { text: body };
  }
}

async function checked(response) {
  if (response.ok) return response;
  throw new ApiError(response.status, refusal(await response.text()));
}

export async function apiJson(url, { method = 'GET', body, keepsToken } = {}) {
  const options = body === undefined
    ? { method, keepsToken }
    : { method, keepsToken, body: JSON.stringify(body), headers: { 'Content-Type': 'application/json' } };
  const response = await checked(await apiFetch(url, options));
  const text = await response.text();
  return text ? JSON.parse(text) : null;
}

export async function apiBlob(url) {
  return (await checked(await apiFetch(url))).blob();
}

export async function postBytes(url, bytes) {
  return (await checked(await apiFetch(url, { method: 'POST', body: bytes }))).json();
}

export function signedInClaims() {
  const payload = storedToken()?.split('.')[1];
  if (!payload) return null;
  return JSON.parse(atob(payload.replaceAll('-', '+').replaceAll('_', '/')));
}
