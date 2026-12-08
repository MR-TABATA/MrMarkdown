import { describe, expect, it } from 'vitest';
import { fetchErrorKey, importErrorKey, tableErrorKey } from './web-import';

describe('fetchErrorKey', () => {
  it('maps every reason webpage.rs returns to its own message', () => {
    expect(fetchErrorKey('bad-url').key).toBe('urlBad');
    expect(fetchErrorKey('blocked-address').key).toBe('urlBlocked');
    expect(fetchErrorKey('not-html').key).toBe('urlNotHtml');
    expect(fetchErrorKey('too-large').key).toBe('urlTooLarge');
    expect(fetchErrorKey('too-many-redirects').key).toBe('urlRedirects');
    expect(fetchErrorKey('no-body').key).toBe('urlNoBody');
    expect(fetchErrorKey('timeout').key).toBe('urlTimeout');
  });

  it('carries the HTTP status', () => {
    expect(fetchErrorKey('http-status:404')).toEqual({ key: 'urlStatus', params: { n: '404' } });
    expect(fetchErrorKey('http-status:503').params?.n).toBe('503');
  });

  it('shows the underlying reason for anything else, without the internal prefix', () => {
    expect(fetchErrorKey('fetch-failed:dns error')).toEqual({ key: 'urlFailed', params: { e: 'dns error' } });
    expect(fetchErrorKey('something odd').params?.e).toBe('something odd');
  });

  it('is not fooled by the status text of another reason', () => {
    // 「too-large」を含む理由は、HTTP の数字より先に判定される。
    expect(fetchErrorKey('too-large').key).toBe('urlTooLarge');
  });
});

describe('importErrorKey', () => {
  it('maps the four reasons convert_file returns, and nothing else, to their own messages', () => {
    expect(importErrorKey('empty-conversion').key).toBe('importEmpty');
    expect(importErrorKey('no-body').key).toBe('importEmpty');
    expect(importErrorKey('not-a-table').key).toBe('importNotTable');
    expect(importErrorKey('too-large').key).toBe('importTooLarge');
    // 名前に同じ語が入っているだけの別の失敗は、振り分けない。
    expect(importErrorKey('No such file: /x/too-large.csv (os error 2)')).toEqual({
      key: 'openFailed',
      params: { e: 'No such file: /x/too-large.csv (os error 2)' },
    });
    expect(importErrorKey('Unsupported file type').key).toBe('openFailed');
  });
});

describe('tableErrorKey', () => {
  it('tells "already a table" from "cannot be a table"', () => {
    expect(tableErrorKey('already-a-table')).toBe('textToTableAlready');
    expect(tableErrorKey('not-a-table')).toBe('textToTableNone');
    expect(tableErrorKey('empty-conversion')).toBe('textToTableNone');
    expect(tableErrorKey('')).toBe('textToTableNone');
  });
});
