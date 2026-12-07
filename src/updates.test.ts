import { describe, expect, it } from 'vitest';
import { isSignatureError, launchCheckEnabled, shouldAnnounce } from './updates';

describe('launchCheckEnabled', () => {
  it('is on by default and on for any stored value except an explicit off', () => {
    expect(launchCheckEnabled(null)).toBe(true);
    expect(launchCheckEnabled('1')).toBe(true);
    expect(launchCheckEnabled('')).toBe(true);
  });
  it('is off only when stored as 0', () => {
    expect(launchCheckEnabled('0')).toBe(false);
  });
});

describe('shouldAnnounce', () => {
  it('announces a version nobody has dismissed', () => {
    expect(shouldAnnounce('1.24.0', null)).toBe(true);
  });
  it('stays quiet about the version that was dismissed, but not about a newer one', () => {
    expect(shouldAnnounce('1.24.0', '1.24.0')).toBe(false);
    expect(shouldAnnounce('1.24.1', '1.24.0')).toBe(true);
  });
});

describe('isSignatureError', () => {
  it('recognises the plugin\'s signature failure, and nothing else', () => {
    expect(isSignatureError('The signature verification failed')).toBe(true);
    expect(isSignatureError('error sending request for url (offline)')).toBe(false);
  });
});
