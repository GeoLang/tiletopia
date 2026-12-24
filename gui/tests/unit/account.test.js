import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { accountLink } from '../../src/account/account-links.js';
import { codeChallenge } from '../../src/account/single-sign-on.js';
import { apiJson, storedToken } from '../../src/api.js';

vi.mock('cesium', () => ({}));

describe('account links', () => {
  it('reads each kind of link and leaves page addresses alone', () => {
    expect(accountLink('#sso_code=a-b_c')).toEqual({ name: 'sso_code', value: 'a-b_c' });
    expect(accountLink('#password_reset=t')).toEqual({ name: 'password_reset', value: 't' });
    expect(accountLink('#invitation=t')).toEqual({ name: 'invitation', value: 't' });
    for (const hash of ['', '#/assets', '#/stories/3f0c']) expect(accountLink(hash)).toBeUndefined();
  });

  // the verifier and challenge of RFC 7636, appendix B
  it('derives the PKCE challenge', async () => {
    expect(await codeChallenge('dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk')).toBe('E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM');
  });
});

describe('a refused password', () => {
  beforeEach(() => localStorage.setItem('tiletopia-token', 'a.b.c'));
  afterEach(() => {
    localStorage.clear();
    vi.unstubAllGlobals();
  });

  function refuse({ sessionStatus }) {
    vi.stubGlobal('fetch', vi.fn(async (url) => new Response('{}', { status: url.endsWith('/users/me') ? sessionStatus : 401 })));
    return apiJson('/api/v1/auth/password/change', { method: 'POST', body: {}, keepsToken: true });
  }

  it('keeps the login while the session lives', async () => {
    await expect(refuse({ sessionStatus: 200 })).rejects.toMatchObject({ status: 401 });
    await vi.waitFor(() => expect(fetch).toHaveBeenCalledTimes(2));
    expect(storedToken()).toBe('a.b.c');
  });

  it('ends the login when the session has ended', async () => {
    await expect(refuse({ sessionStatus: 401 })).rejects.toMatchObject({ status: 401 });
    await vi.waitFor(() => expect(storedToken()).toBeNull());
  });
});
