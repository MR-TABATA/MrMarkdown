// SNS の投稿画面（Web Intent）に、本文を入れた状態で開くための部品。投稿はしない。
// 対象は、プレビューの ```text のコードブロック（`text x` / `text threads` で送り先を絞れる）。
import type { MarkedExtension } from 'marked';
import { escapeHtml } from './markdown';
import { graphemes } from './search-norm';

export type PostTargetId = 'x' | 'threads';

export interface PostCount {
  used: number;
  limit: number;
}

export interface PostTarget {
  id: PostTargetId;
  labelKey: 'openInX' | 'openInThreads';
  intentUrl: (text: string) => string;
  count: (text: string) => PostCount;
}

/** ボタンと字数を出すかの設定。初期値は非表示（投稿しない人の画面を変えない）。 */
export const POST_BAR_KEY = 'mrdown.postBar';
export const postBarEnabled = (stored: string | null) => stored === '1';

/** 上限までの残りがこれより少ないと知らせる。 */
export const WARN_BELOW = 10;

// X の重みは、公式の定義 v3（twitter-text の config/v3.json）。重み 1 の範囲で、ほかは 2。
const X_LIGHT: ReadonlyArray<readonly [number, number]> = [
  [0, 4351],
  [8192, 8205],
  [8208, 8223],
  [8242, 8247],
];
const X_URL_LENGTH = 23;
// 後ろの句読点やかっこは URL に含めない。日本語が続けて書かれても切れるように、ASCII だけを拾う。
const URL_TAIL = String.raw`[!-~]*[^\s.,:;!?'")\]}>\u0080-\uFFFF]`;
// X は「mrktools.app」のような http の無いドメインも URL と数える（twitter-text の判定）。
// 末尾は、国別の 2 文字（公式の validCCTLD の ASCII 分）と、よく使う一般の末尾だけを見る。全部の一覧は持たない。
const COUNTRY_TLDS =
  'ac|ad|ae|af|ag|ai|al|am|an|ao|aq|ar|as|at|au|aw|ax|az|ba|bb|bd|be|bf|bg|bh|bi|bj|bl|bm|bn|bo|bq|br|bs|bt|bv|bw|by|bz|ca|cc|cd|cf|cg|ch|ci|ck|cl|cm|cn|co|cr|cu|cv|cw|cx|cy|cz|de|dj|dk|dm|do|dz|ec|ee|eg|eh|er|es|et|eu|fi|fj|fk|fm|fo|fr|ga|gb|gd|ge|gf|gg|gh|gi|gl|gm|gn|gp|gq|gr|gs|gt|gu|gw|gy|hk|hm|hn|hr|ht|hu|id|ie|il|im|in|io|iq|ir|is|it|je|jm|jo|jp|ke|kg|kh|ki|km|kn|kp|kr|kw|ky|kz|la|lb|lc|li|lk|lr|ls|lt|lu|lv|ly|ma|mc|md|me|mf|mg|mh|mk|ml|mm|mn|mo|mp|mq|mr|ms|mt|mu|mv|mw|mx|my|mz|na|nc|ne|nf|ng|ni|nl|no|np|nr|nu|nz|om|pa|pe|pf|pg|ph|pk|pl|pm|pn|pr|ps|pt|pw|py|qa|re|ro|rs|ru|rw|sa|sb|sc|sd|se|sg|sh|si|sj|sk|sl|sm|sn|so|sr|ss|st|su|sv|sx|sy|sz|tc|td|tf|tg|th|tj|tk|tl|tm|tn|to|tp|tr|tt|tv|tw|tz|ua|ug|uk|um|us|uy|uz|va|vc|ve|vg|vi|vn|vu|wf|ws|ye|yt|za|zm|zw';
const GENERIC_TLDS = 'com|net|org|app|dev|info|biz|xyz|tech|online|site|shop|blog|page|cloud|edu|gov';
const URL_PATTERN = new RegExp(
  String.raw`https?:\/\/${URL_TAIL}|(?:[a-z0-9](?:[a-z0-9_-]*[a-z0-9])?\.)+(?:${GENERIC_TLDS}|${COUNTRY_TLDS})(?![a-z0-9@+-])(?:\/(?:${URL_TAIL})?)?`,
  'gi'
);
// http の無いドメインは、直前がこれらなら URL にしない（メールアドレスや、ファイルの場所の一部）。
const NOT_BEFORE_BARE_DOMAIN = /[-_./@$#a-z0-9]/i;
// 既定で絵文字として表示されるもの・絵文字の指定（FE0F）が付いたもの・キーキャップ。© や ™ は含めない。
const EMOJI = /\p{Emoji_Presentation}|\uFE0F|\u20E3/u;
const JAPANESE = /[\p{Script=Hiragana}\p{Script=Katakana}\p{Script=Han}]/u;

function lightWeight(text: string): number {
  let total = 0;
  for (const { segment: g } of graphemes(text)) {
    if (EMOJI.test(g)) {
      total += 2;
      continue;
    }
    for (const ch of g) {
      const cp = ch.codePointAt(0)!;
      total += X_LIGHT.some(([from, to]) => cp >= from && cp <= to) ? 1 : 2;
    }
  }
  return total;
}

/** X の 280 側の数え方。 */
export function xWeightedLength(text: string): number {
  const s = text.normalize('NFC');
  let total = 0;
  let counted = 0; // ここまで数えた
  for (const match of s.matchAll(URL_PATTERN)) {
    const bare = !/^https?:/i.test(match[0]);
    if (bare && NOT_BEFORE_BARE_DOMAIN.test(s.charAt(match.index - 1))) continue;
    total += lightWeight(s.slice(counted, match.index)) + X_URL_LENGTH;
    counted = match.index + match[0].length;
  }
  return total + lightWeight(s.slice(counted));
}

/** 日本語の原稿は 140 字（280 側の数の半分、切り上げ）、ほかは 280。 */
export function xCount(text: string): PostCount {
  const weighted = xWeightedLength(text);
  return JAPANESE.test(text) ? { used: Math.ceil(weighted / 2), limit: 140 } : { used: weighted, limit: 280 };
}

/** Threads: 上限 500。絵文字は UTF-8 のバイト数、ほかは 1 文字ずつ。 */
export function threadsCount(text: string): PostCount {
  const utf8 = new TextEncoder();
  let used = 0;
  for (const { segment: g } of graphemes(text)) used += EMOJI.test(g) ? utf8.encode(g).length : Array.from(g).length;
  return { used, limit: 500 };
}

export const POST_TARGETS: readonly PostTarget[] = [
  { id: 'x', labelKey: 'openInX', intentUrl: (s) => `https://x.com/intent/tweet?text=${encodeURIComponent(s)}`, count: xCount },
  {
    id: 'threads',
    labelKey: 'openInThreads',
    intentUrl: (s) => `https://www.threads.com/intent/post?text=${encodeURIComponent(s)}`,
    count: threadsCount,
  },
];

export type CountState = 'ok' | 'warn' | 'over';

export function countState({ used, limit }: PostCount): CountState {
  const left = limit - used;
  if (left < 0) return 'over';
  return left < WARN_BELOW ? 'warn' : 'ok';
}

/** コードブロックの本文。描画で末尾に足される改行は、投稿に含めない。 */
export function postText(codeText: string): string {
  return codeText.replace(/\n+$/, '');
}

/** ブロックの言語（`language-text`）と指定（data-post）から、出す送り先を決める。 */
export function targetsFor(className: string, only: string | undefined): readonly PostTarget[] {
  if (!className.split(/\s+/).includes('language-text')) return [];
  const chosen = POST_TARGETS.filter((target) => target.id === only);
  return chosen.length ? chosen : POST_TARGETS;
}

// marked は、コードブロックの言語のうち最初の 1 語しか残さないので、`text x` の 2 語目を data-post に移す。
export const postFenceExtension: MarkedExtension = {
  renderer: {
    code({ lang, text }) {
      const [first, only] = (lang ?? '').trim().split(/\s+/);
      if (first !== 'text' || !only) return false; // ほかは marked の描画のまま
      const body = `${text.replace(/\n$/, '')}\n`;
      return `<pre><code class="language-text" data-post="${escapeHtml(only)}">${escapeHtml(body)}</code></pre>\n`;
    },
  },
};
