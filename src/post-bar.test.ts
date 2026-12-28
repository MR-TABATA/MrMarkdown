// @vitest-environment happy-dom
import { describe, it, expect, beforeEach, vi } from 'vitest';
import { Marked } from 'marked';
import { addPostBars, isSearchableText, labelPostCount, refreshPostBars, type PostBarHost } from './post-bar';
import { postFenceExtension } from './post-intent';
import { stripInteractive } from './export';
import { setLang } from './i18n';

// i18n は読み込んだ時点で localStorage を読む。Node 自身の（中身の無い）localStorage が、
// テスト用の DOM のものを隠すので、読み込みより前に差し替える。
vi.hoisted(() => {
  const stored = new Map<string, string>();
  vi.stubGlobal('localStorage', {
    getItem: (k: string) => stored.get(k) ?? null,
    setItem: (k: string, v: string) => void stored.set(k, v),
    removeItem: (k: string) => void stored.delete(k),
  });
});

const marked = new Marked(postFenceExtension);
function render(md: string): HTMLElement {
  const root = document.createElement('div');
  root.innerHTML = marked.parse(md) as string;
  document.body.replaceChildren(root);
  return root;
}
const host = (over: Partial<PostBarHost> = {}): PostBarHost => ({
  enabled: () => true,
  open: async () => {},
  onError: () => {},
  ...over,
});
const bars = (root: HTMLElement) => root.querySelectorAll('.post-bar').length;
const labels = (root: HTMLElement) => Array.from(root.querySelectorAll('.post-open'), (b) => b.textContent);
const block = '```text\n画像\n```';

beforeEach(() => setLang('ja'));

describe('addPostBars', () => {
  it('設定がオフなら出ない', () => {
    const root = render(block);
    addPostBars(root, host({ enabled: () => false }));
    expect(bars(root)).toBe(0);
  });

  it('text x は X だけ。ts と空の text には出ない', () => {
    const root = render('```text x\na\n```');
    addPostBars(root, host());
    expect(labels(root)).toEqual(['X で開く']);
    const other = render('```ts\na\n```\n\n```text\n```');
    addPostBars(other, host());
    expect(bars(other)).toBe(0);
  });

  it('開けなかったら、理由つきの文を渡す', async () => {
    const root = render(block);
    const messages: string[] = [];
    addPostBars(root, host({ open: () => Promise.reject('denied'), onError: (m) => messages.push(m) }));
    root.querySelector<HTMLButtonElement>('.post-open')!.click();
    await new Promise((resolve) => setTimeout(resolve));
    expect(messages).toEqual(['投稿画面を開けませんでした: denied']);
  });

  it('オン→オフ→オンで、帯は 1 個→0 個→1 個', () => {
    const root = render(block);
    let on = true;
    const h = host({ enabled: () => on });
    addPostBars(root, h);
    expect(bars(root)).toBe(1);
    on = false;
    refreshPostBars(root, h);
    expect(bars(root)).toBe(0);
    on = true;
    refreshPostBars(root, h);
    refreshPostBars(root, h);
    expect(bars(root)).toBe(1);
  });
});

describe('labelPostCount', () => {
  it.each([
    [490, '490 / 500', '490 / 500'],
    [491, '残り 9', '9 left'],
    [500, '残り 0', '0 left'],
    [501, '1 字超過', '1 over'],
  ])('%i / 500', (used, ja, en) => {
    const count = document.createElement('span');
    count.dataset.used = String(used);
    count.dataset.limit = '500';
    labelPostCount(count);
    expect(count.textContent).toBe(ja);
    setLang('en');
    labelPostCount(count);
    expect(count.textContent).toBe(en);
  });
});

describe('帯は文書の中身ではない', () => {
  it('書き出しからは消え、本文のコードは残る', () => {
    const root = render(block);
    addPostBars(root, host());
    stripInteractive(root);
    expect(bars(root)).toBe(0);
    expect(root.querySelector('code')!.textContent).toBe('画像\n');
  });

  it('検索は、帯の「画像」を数えない', () => {
    const root = render(block);
    addPostBars(root, host());
    const walker = document.createTreeWalker(root, NodeFilter.SHOW_TEXT);
    const hits: string[] = [];
    for (let n = walker.nextNode(); n; n = walker.nextNode()) {
      if (isSearchableText(n) && n.nodeValue!.includes('画像')) hits.push(n.nodeValue!);
    }
    expect(hits).toEqual(['画像\n']);
  });
});
