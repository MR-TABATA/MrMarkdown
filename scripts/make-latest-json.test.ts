import { describe, expect, it } from 'vitest';
// @ts-expect-error — a plain .mjs script, imported only for its pure function
import { buildLatestJson } from './make-latest-json.mjs';

const base = {
  tag: 'v1.24.0',
  repo: 'MR-TABATA/MrMarkdown',
  notes: '## Notes\n',
  sigs: { aarch64: 'SIG-ARM\n', x64: 'SIG-X64\n' },
  now: new Date('2026-12-08T00:00:00Z'),
};

describe('buildLatestJson', () => {
  it('lists both Macs with the tarball URL of this tag and its own signature', () => {
    const j = buildLatestJson(base);
    expect(j.version).toBe('1.24.0');
    expect(j.pub_date).toBe('2026-12-08T00:00:00.000Z');
    expect(j.platforms['darwin-aarch64']).toEqual({
      signature: 'SIG-ARM',
      url: 'https://github.com/MR-TABATA/MrMarkdown/releases/download/v1.24.0/MrMarkdown_aarch64.app.tar.gz',
    });
    expect(j.platforms['darwin-x86_64'].url).toMatch(/\/v1\.24\.0\/MrMarkdown_x64\.app\.tar\.gz$/);
    expect(j.platforms['darwin-x86_64'].signature).toBe('SIG-X64');
  });
  it('refuses a missing or blank signature', () => {
    expect(() => buildLatestJson({ ...base, sigs: { aarch64: 'A' } })).toThrow(/x64/);
    expect(() => buildLatestJson({ ...base, sigs: { aarch64: ' \n', x64: 'B' } })).toThrow(/aarch64/);
  });
  it('refuses a tag that is not vX.Y.Z', () => {
    expect(() => buildLatestJson({ ...base, tag: '1.24.0' })).toThrow();
    expect(() => buildLatestJson({ ...base, tag: 'v1.24' })).toThrow();
  });
});
