import test from 'node:test';
import assert from 'node:assert/strict';
import { JSDOM } from 'jsdom';
import { createServer } from 'vite';
import React from 'react';
import { createRoot } from 'react-dom/client';
import { flushSync } from 'react-dom';

test('resolveVaultRelativeLink and Markdown allow vault-bounded wiki/raw links and block escapes/unsafe schemes', async () => {
  const server = await createServer({ server: { middlewareMode: true, watch: null }, logLevel: 'silent' });
  const dom = new JSDOM('<!doctype html><div id="root"></div>');
  const previous = { window: globalThis.window, document: globalThis.document };
  globalThis.window = dom.window;
  globalThis.document = dom.window.document;
  let root;
  try {
    const { default: Markdown, resolveVaultRelativeLink, urlTransform } = await server.ssrLoadModule('/src/workspace/Markdown.tsx');

    // Vault-bounded relative path resolution + percent-encoded Chinese & NFC normalization
    assert.deepEqual(
      resolveVaultRelativeLink('wiki/plan.md', './other-note.md'),
      { kind: 'wiki', relPath: 'wiki/other-note.md' },
    );
    assert.deepEqual(
      resolveVaultRelativeLink('wiki/plan.md', './memivy-%E6%9C%AC%E5%9C%B0.md'),
      { kind: 'wiki', relPath: 'wiki/memivy-本地.md' },
    );
    assert.deepEqual(
      resolveVaultRelativeLink('wiki/plan.md', './cafe%CC%81.md'),
      { kind: 'wiki', relPath: 'wiki/caf\u00e9.md' },
    );
    assert.deepEqual(
      resolveVaultRelativeLink('wiki/plan.md', '../raw/2026-12/2026-12-24-185110-k7m2p9.md'),
      { kind: 'raw', relPath: 'raw/2026-12/2026-12-24-185110-k7m2p9.md' },
    );
    assert.deepEqual(
      resolveVaultRelativeLink('wiki/sub/deep.md', '../../raw/2026-12/capture.md#section'),
      { kind: 'raw', relPath: 'raw/2026-12/capture.md' },
    );
    // Blocked escapes, percent-encoded traversal, hidden dirs, _index, absolute paths, unsafe schemes
    assert.equal(resolveVaultRelativeLink('wiki/plan.md', './%2e%2e/%2e%2e/secret.md'), null);
    assert.equal(resolveVaultRelativeLink('wiki/plan.md', './%2e%2e%2fsecret.md'), null);
    assert.equal(resolveVaultRelativeLink('wiki/plan.md', './%2e/secret.md'), null);
    assert.equal(resolveVaultRelativeLink('wiki/plan.md', './bad%00.md'), null);
    assert.equal(resolveVaultRelativeLink('wiki/plan.md', '../.trash/deleted.md'), null);
    assert.equal(resolveVaultRelativeLink('wiki/plan.md', '../.memivy/state.md'), null);
    assert.equal(resolveVaultRelativeLink('wiki/plan.md', './_index/col_01.md'), null);
    assert.equal(resolveVaultRelativeLink('wiki/plan.md', '../../../etc/passwd.md'), null);
    assert.equal(resolveVaultRelativeLink('wiki/plan.md', '../../secrets.md'), null);
    assert.equal(resolveVaultRelativeLink('wiki/plan.md', '../index.md'), null);
    assert.equal(resolveVaultRelativeLink('wiki/plan.md', '/etc/passwd'), null);
    assert.equal(resolveVaultRelativeLink('wiki/plan.md', 'file:///etc/passwd'), null);
    assert.equal(resolveVaultRelativeLink('wiki/plan.md', 'javascript:alert(1)'), null);
    assert.equal(resolveVaultRelativeLink('wiki/plan.md', '..\\raw\\2026-12\\a.md'), null);

    // urlTransform allowlist (supports ext:<12hex>, rejects dot traversal)
    assert.equal(urlTransform('memivy://wiki/pg_01'), 'memivy://wiki/pg_01');
    assert.equal(urlTransform('memivy://wiki/ext:0123456789ab'), 'memivy://wiki/ext:0123456789ab');
    assert.equal(urlTransform('memivy://wiki/..'), '');
    assert.equal(urlTransform('memivy://wiki/.'), '');
    assert.equal(urlTransform('memivy://raw/2026-12-24-185110-k7m2p9'), 'memivy://raw/2026-12-24-185110-k7m2p9');
    assert.equal(urlTransform('./other.md'), './other.md');
    assert.equal(urlTransform('javascript:alert(1)'), '');
    assert.equal(urlTransform('file:///etc/passwd'), '');

    // Interactive DOM click routing
    const sources = [];
    const navLinks = [];
    root = createRoot(document.getElementById('root'));
    const md = [
      '[Wiki ID](memivy://wiki/pg_01)',
      '[Ext Wiki](memivy://wiki/ext:0123456789ab)',
      '[Bad Dot](memivy://wiki/..)',
      '[Raw ID](memivy://raw/raw_01)',
      '[Sibling](./sibling.md)',
      '[Chinese](./memivy-%E6%9C%AC%E5%9C%B0.md)',
      '[Raw Relative](../raw/2026-12/capture.md)',
      '[Encoded Escape](./%2e%2e/%2e%2e/secret.md)',
      '[Encoded Slash](./%2e%2e%2fsecret.md)',
      '[Trash Link](../.trash/deleted.md)',
      '[Index Link](./_index/col_01.md)',
      '[Escape](../../../etc/passwd.md)',
      '[File](file:///etc/passwd)',
      '[JS](javascript:alert(1))',
      '[External](https://example.com)',
    ].join('\n\n');
    flushSync(() =>
      root.render(
        React.createElement(Markdown, {
          text: md,
          currentPath: 'wiki/current.md',
          onSource: s => sources.push(s),
          onNavigateLink: target => navLinks.push(target),
        }),
      ),
    );

    const buttons = [...document.querySelectorAll('button.markdown-citation')];
    assert.equal(buttons.length, 6);
    buttons.forEach(btn => flushSync(() => btn.click()));
    assert.deepEqual(sources, [
      { kind: 'wiki', id: 'pg_01' },
      { kind: 'wiki', id: 'ext:0123456789ab' },
      { kind: 'raw', id: 'raw_01' },
    ]);
    assert.deepEqual(navLinks, [
      { kind: 'wiki', relPath: 'wiki/sibling.md' },
      { kind: 'wiki', relPath: 'wiki/memivy-本地.md' },
      { kind: 'raw', relPath: 'raw/2026-12/capture.md' },
    ]);

    const anchors = [...document.querySelectorAll('a')];
    assert.equal(anchors.length, 1);
    assert.equal(anchors[0].getAttribute('href'), 'https://example.com');
  } finally {
    if (root) flushSync(() => root.unmount());
    await new Promise(resolve => setTimeout(resolve, 20));
    globalThis.window = previous.window;
    globalThis.document = previous.document;
    dom.window.close();
    await server.close();
  }
});
