import { describe, expect, it } from 'vitest';
import { getUser } from './handlers';
import { runHandler } from './jobs';

describe('api', () => {
  it('answers with the requested user', () => {
    let body: unknown;
    getUser({ params: { id: '1' } }, { json: (value) => (body = value) });
    expect(body).toMatchObject({ id: '1', at: '1970-01-01' });
  });

  it('runs a job handler by name', () => {
    expect(runHandler('welcome', '1')).toBe('welcome 1');
  });
});
