// プレビューの ```text ブロックの下に付ける、投稿ボタンと字数の帯（画面の部品）。
import { t } from './i18n';
import { countState, postText, targetsFor, type PostTarget } from './post-intent';

export interface PostBarHost {
  /** 設定がオンか。 */
  enabled: () => boolean;
  /** 投稿画面をブラウザで開く。 */
  open: (url: string) => Promise<void>;
  /** 開けなかったときに、画面に出す文を受け取る。 */
  onError: (message: string) => void;
}

// An arrow leaving the app: the button opens the browser, it does not post.
const POST_OPEN_ICON =
  '<svg viewBox="0 0 16 16" width="11" height="11" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M5 11l6-6M6 5h5v5"/></svg>';

export function addPostBars(root: HTMLElement, host: PostBarHost): void {
  if (!host.enabled()) return;
  root.querySelectorAll<HTMLElement>('pre > code').forEach((code) => {
    const targets = targetsFor(code.className, code.dataset.post);
    const text = postText(code.textContent ?? '');
    if (!targets.length || !text) return;
    const bar = document.createElement('div');
    bar.className = 'post-bar';
    for (const target of targets) bar.appendChild(postButton(target, text, host));
    const note = document.createElement('span');
    note.className = 'post-note';
    note.dataset.i18n = 'postImageNote';
    note.textContent = t('postImageNote');
    bar.appendChild(note);
    code.parentElement!.after(bar);
  });
}

/** 設定を切り替えたとき、開いている文書にすぐ反映する。 */
export function refreshPostBars(root: HTMLElement, host: PostBarHost): void {
  root.querySelectorAll('.post-bar').forEach((bar) => bar.remove());
  addPostBars(root, host);
}

function postButton(target: PostTarget, text: string, host: PostBarHost): HTMLElement {
  const item = document.createElement('span');
  item.className = 'post-item';
  const btn = document.createElement('button');
  btn.type = 'button';
  btn.className = 'post-open';
  // The label sits in its own span: relabelling a [data-i18n] node replaces its
  // whole content, which would take the icon with it.
  const label = document.createElement('span');
  label.dataset.i18n = target.labelKey;
  label.textContent = t(target.labelKey);
  btn.append(label);
  btn.insertAdjacentHTML('beforeend', POST_OPEN_ICON);
  btn.addEventListener('click', async () => {
    try {
      await host.open(target.intentUrl(text));
    } catch (e) {
      host.onError(t('postOpenFailed', { e: String(e) }));
    }
  });
  const { used, limit } = target.count(text);
  const state = countState({ used, limit });
  const meter = document.createElement('span');
  meter.className = `post-meter ${state}`;
  meter.setAttribute('aria-hidden', 'true');
  meter.style.setProperty('--fill', `${Math.min(100, (used / limit) * 100)}%`);
  const count = document.createElement('span');
  count.className = `post-count ${state}`;
  count.dataset.used = String(used);
  count.dataset.limit = String(limit);
  labelPostCount(count);
  item.append(btn, meter, count);
  return item;
}

// Separate from the render so a language switch can relabel the counts in place.
export function labelPostCount(count: HTMLElement): void {
  const used = Number(count.dataset.used);
  const limit = Number(count.dataset.limit);
  const state = countState({ used, limit });
  count.textContent =
    state === 'over' ? t('postOver', { n: String(used - limit) })
    : state === 'warn' ? t('postLeft', { n: String(limit - used) })
    : `${used} / ${limit}`;
}

/** 文書内の検索の対象にする文字か。帯は文書の中身ではないので除く。 */
export function isSearchableText(node: Node): boolean {
  return !!node.nodeValue && !node.parentElement?.closest('.post-bar');
}
