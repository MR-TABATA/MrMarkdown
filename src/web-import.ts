// URL から開く（`fetch_page`）の、Rust 側が返す理由を、画面の文言（i18n のキー）に直す。
// Rust の `webpage.rs` の定数（`blocked-address` など）と対応する。片方だけ足すと、理由が
// 「取得に失敗しました: <生の文字列>」になって、何が悪かったのか分からなくなる。

import type { Key } from './i18n';

// Rust のコマンド（`convert_file`・`table_from_text`）が返す理由は、定数の文字列そのもの。ファイル名や OS の
// エラーに同じ語が入っていても拾わないよう、完全に一致したときだけ振り分ける。
const isReason = (reason: string, code: string) => reason.trim() === code;

/** ファイルを開く（取り込み）に失敗したときの、画面の文言。 */
export function importErrorKey(reason: string): { key: Key; params?: Record<string, string> } {
  if (isReason(reason, 'empty-conversion') || isReason(reason, 'no-body')) return { key: 'importEmpty' };
  if (isReason(reason, 'not-a-table')) return { key: 'importNotTable' };
  if (isReason(reason, 'too-large')) return { key: 'importTooLarge' };
  return { key: 'openFailed', params: { e: reason } };
}

/** 「選択を表に」に失敗したときの、画面の文言。 */
export function tableErrorKey(reason: string): Key {
  return isReason(reason, 'already-a-table') ? 'textToTableAlready' : 'textToTableNone';
}

export type FetchError = { key: Key; params?: Record<string, string> };

export function fetchErrorKey(reason: string): FetchError {
  // Tauri は Rust の Err(String) をそのまま文字列で返す。念のため、前後の文言があっても拾う。
  if (reason.includes('bad-url')) return { key: 'urlBad' };
  if (reason.includes('blocked-address')) return { key: 'urlBlocked' };
  if (reason.includes('not-html')) return { key: 'urlNotHtml' };
  if (reason.includes('too-large')) return { key: 'urlTooLarge' };
  if (reason.includes('too-many-redirects')) return { key: 'urlRedirects' };
  if (reason.includes('no-body')) return { key: 'urlNoBody' };
  if (reason.includes('timeout')) return { key: 'urlTimeout' };
  const status = /http-status:(\d{3})/.exec(reason);
  if (status) return { key: 'urlStatus', params: { n: status[1] } };
  return { key: 'urlFailed', params: { e: reason.replace(/^fetch-failed:/, '') } };
}
