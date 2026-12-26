import { describe, expect, it } from 'vitest';
import { renderDate } from './view';

describe('renderDate', () => {
  it('wraps the day', () => {
    expect(renderDate(new Date(0))).toBe('<time>1970-01-01</time>');
  });
});
