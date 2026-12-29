import { apiFetch } from './client'

/** Signing in is a full page navigation: the backend redirects to authentik. */
export const LOGIN_URL = '/api/auth/oidc/login'

const realAuthApi = {
  /** Resolves if the session cookie is valid; rejects with a 401 ApiError otherwise. */
  me: () => apiFetch<void>('/auth/me'),

  logout: () => apiFetch<void>('/auth/logout', { method: 'POST' }),
}

// Mock mode has no backend, so it is always "logged in".
const mockAuthApi: typeof realAuthApi = {
  me: async () => {},
  logout: async () => {},
}

export const authApi = import.meta.env.VITE_USE_MOCKS === 'true' ? mockAuthApi : realAuthApi
