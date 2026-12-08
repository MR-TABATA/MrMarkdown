// Update checks: the small decisions that don't need a window to test.

export const UPDATE_CHECK_KEY = 'mrdown.checkUpdates';

/** Pasting rich HTML as Markdown is on unless turned off ('0'). */
export const PASTE_HTML_KEY = 'mrdown.pasteHtml';
export function pasteHtmlEnabled(raw: string | null): boolean {
  return raw !== '0';
}

/** The launch-time check is on unless the person turned it off ('0'). */
export function launchCheckEnabled(raw: string | null): boolean {
  return raw !== '0';
}

/**
 * Whether to announce `version` on its own (without being asked). A version the
 * person already said "later" to stays quiet for the rest of the session; asking
 * from the menu always shows it.
 */
export function shouldAnnounce(version: string, dismissed: string | null): boolean {
  return version !== dismissed;
}

/** The updater's own message when the downloaded file does not match its signature (the plugin words it in English). */
export function isSignatureError(message: string): boolean {
  return /signature/i.test(message);
}
