import { describe, it, expect } from 'vitest';
import { Marked } from 'marked';
import {
  POST_TARGETS,
  countState,
  postBarEnabled,
  postFenceExtension,
  postText,
  targetsFor,
  threadsCount,
  xCount,
  xWeightedLength,
} from './post-intent';

const ids = (cls: string, only?: string) => targetsFor(cls, only).map((t) => t.id);

describe('xCount', () => {
  it('http の無いドメインも 23。メールアドレスや、末尾でない点は URL にしない', () => {
    expect(xWeightedLength('mrktools.app')).toBe(23);
    expect(xWeightedLength('詳しくは mrktools.app/mrcodereview/ へ')).toBe(9 + 23 + 3);
    expect(xWeightedLength('a@example.com')).toBe(13);
    expect(xWeightedLength('node.js')).toBe(7);
    expect(xWeightedLength('e.g. this')).toBe(9);
    expect(xWeightedLength('example.commit')).toBe(14);
  });

  it('漢字だけ・カタカナだけでも日本語。句読点だけでは日本語にしない', () => {
    expect(xCount('投稿').limit).toBe(140);
    expect(xCount('テスト').limit).toBe(140);
    expect(xCount('hello、').limit).toBe(280);
  });

  it('重み 1 の範囲の境目', () => {
    const weight = (cp: number) => xWeightedLength(String.fromCodePoint(cp));
    expect([4351, 4352, 8205, 8206].map(weight)).toEqual([1, 2, 1, 2]);
    expect(xWeightedLength('“')).toBe(1);
    expect(xWeightedLength('…')).toBe(2);
  });

  it('英語は 280、改行は 1', () => {
    expect(xCount(`${'a'.repeat(139)}\n${'a'.repeat(140)}`)).toEqual({ used: 280, limit: 280 });
  });

  it('日本語は 140 字で、半角 2 字が 1 字', () => {
    expect(xCount('あ'.repeat(140))).toEqual({ used: 140, limit: 140 });
    expect(xCount('あab')).toEqual({ used: 2, limit: 140 });
    expect(xCount('あa')).toEqual({ used: 2, limit: 140 }); // 端数は切り上げ
  });

  it('URL は長さによらず 23。後ろの句点と、続く日本語は URL に含めない', () => {
    expect(xWeightedLength('https://mrktools.app/mrcodereview/')).toBe(23);
    expect(xWeightedLength('https://example.com/a.')).toBe(24);
    expect(xWeightedLength('https://example.com/です')).toBe(23 + 4);
    expect(xWeightedLength('https://a.example https://b.example')).toBe(47);
  });

  it('絵文字は、結合したものでも 2。記号の © は 1', () => {
    expect(xWeightedLength('👨‍👩‍👧')).toBe(2);
    expect(xWeightedLength('🇯🇵')).toBe(2);
    expect(xWeightedLength('©')).toBe(1);
  });

  it('結合文字は NFC にしてから数える', () => {
    expect(xWeightedLength('e\u0301')).toBe(1);
  });
});

describe('threadsCount', () => {
  it('日本語・改行・URL はそのまま、絵文字は UTF-8 のバイト数', () => {
    expect(threadsCount('あい\nう').used).toBe(4);
    expect(threadsCount('https://a.example').used).toBe(17);
    expect(threadsCount('😀a').used).toBe(5);
    expect(threadsCount('👨‍👩‍👧').used).toBe(18);
    expect(threadsCount('🇯🇵').used).toBe(8);
    expect(threadsCount('©').used).toBe(1);
  });
});

describe('countState', () => {
  it.each([
    [490, 'ok'],
    [491, 'warn'],
    [500, 'warn'],
    [501, 'over'],
  ] as const)('%i / 500 は %s', (used, state) => {
    expect(countState({ used, limit: 500 })).toBe(state);
  });

  it('X の日本語・英語も、残り 10 は知らせず、9 は知らせる', () => {
    expect(countState(xCount('あ'.repeat(130)))).toBe('ok');
    expect(countState(xCount('あ'.repeat(131)))).toBe('warn');
    expect(countState(xCount('a'.repeat(270)))).toBe('ok');
    expect(countState(xCount('a'.repeat(271)))).toBe('warn');
  });
});

describe('targetsFor', () => {
  it('text だけに出す。指定があればその先だけ、無い・知らない指定は両方', () => {
    expect(ids('language-text hljs')).toEqual(['x', 'threads']);
    expect(ids('language-text', 'x')).toEqual(['x']);
    expect(ids('language-text', 'threads')).toEqual(['threads']);
    expect(ids('language-text', 'foo')).toEqual(['x', 'threads']);
    expect(ids('language-ts')).toEqual([]);
    expect(ids('')).toEqual([]);
  });
});

describe('postFenceExtension', () => {
  const marked = new Marked(postFenceExtension);
  const html = (md: string) => marked.parse(md) as string;

  it('text x の指定を data-post に残し、本文はエスケープする', () => {
    const out = html('```text x\na <b> & "c"\n```');
    expect(out).toContain('class="language-text" data-post="x"');
    expect(out).toContain('a &lt;b&gt; &amp; &quot;c&quot;\n</code>');
  });

  it('指定の無い text と、ほかの言語は、marked の描画のまま', () => {
    expect(html('```text\na\n```')).not.toContain('data-post');
    expect(html('```ts x\na\n```')).not.toContain('data-post');
  });
});

describe('postBarEnabled', () => {
  it('何も保存されていなければ非表示', () => {
    expect(postBarEnabled(null)).toBe(false);
    expect(postBarEnabled('0')).toBe(false);
    expect(postBarEnabled('1')).toBe(true);
  });
});

describe('POST_TARGETS', () => {
  it('本文を、URL の text に入れる', () => {
    for (const target of POST_TARGETS) {
      const url = new URL(target.intentUrl('あ & #1\nhttps://a.example/?q=1'));
      expect(url.searchParams.get('text')).toBe('あ & #1\nhttps://a.example/?q=1');
    }
  });

  it('開く先のアドレス', () => {
    expect(POST_TARGETS.map((target) => target.intentUrl('a b'))).toEqual([
      'https://x.com/intent/tweet?text=a%20b',
      'https://www.threads.com/intent/post?text=a%20b',
    ]);
  });

  it('描画で足される末尾の改行は、本文に含めない', () => {
    expect(postText('a\n\nb\n')).toBe('a\n\nb');
  });
});
