// Builds latest.json, the feed the in-app updater reads:
//
//   node scripts/make-latest-json.mjs <tag> <owner/repo> <notes.md> <sig-dir> > latest.json
//
// <sig-dir> holds the two signatures the build produced, named after the
// tarballs they sign (MrMarkdown_aarch64.app.tar.gz.sig, MrMarkdown_x64.app.tar.gz.sig).
// It refuses to write a feed with a missing or empty signature: an update the
// app cannot verify is one it will not install, so a broken feed must fail the
// release rather than ship.

import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

export const TARGETS = [
  { platform: 'darwin-aarch64', arch: 'aarch64' },
  { platform: 'darwin-x86_64', arch: 'x64' },
];

/** `sigs` maps arch ('aarch64' | 'x64') to the signature text. */
export function buildLatestJson({ tag, repo, notes, sigs, now = new Date() }) {
  if (!/^v\d+\.\d+\.\d+$/.test(tag)) throw new Error(`tag は vX.Y.Z の形で: ${tag}`);
  const platforms = {};
  for (const { platform, arch } of TARGETS) {
    const signature = (sigs[arch] ?? '').trim();
    if (!signature) throw new Error(`署名が無い、または空: ${arch}`);
    platforms[platform] = {
      signature,
      url: `https://github.com/${repo}/releases/download/${tag}/MrMarkdown_${arch}.app.tar.gz`,
    };
  }
  return { version: tag.slice(1), notes: notes.trim(), pub_date: now.toISOString(), platforms };
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  const [tag, repo, notesFile, sigDir] = process.argv.slice(2);
  if (!tag || !repo || !notesFile || !sigDir) {
    console.error('usage: make-latest-json.mjs <tag> <owner/repo> <notes.md> <sig-dir>');
    process.exit(2);
  }
  const read = (f) => (fs.existsSync(f) ? fs.readFileSync(f, 'utf8') : '');
  const sigs = Object.fromEntries(
    TARGETS.map(({ arch }) => [arch, read(path.join(sigDir, `MrMarkdown_${arch}.app.tar.gz.sig`))]),
  );
  try {
    const json = buildLatestJson({ tag, repo, notes: read(notesFile), sigs });
    process.stdout.write(JSON.stringify(json, null, 2) + '\n');
  } catch (e) {
    console.error(String(e.message ?? e));
    process.exit(1);
  }
}
