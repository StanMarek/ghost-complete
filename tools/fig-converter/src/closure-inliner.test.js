import { describe, it } from 'node:test';
import assert from 'node:assert/strict';
import { readdir, readFile } from 'node:fs/promises';
import { createContext, runInContext } from 'node:vm';

import { analyzeGenerator } from './ast-analyzer.js';
import { inlineClosure } from './closure-inliner.js';
import { convertSingleSpec } from './index.js';

/** Evaluate `source` where nothing from this module is in scope. */
function isolated(source) {
  return runInContext(`(${source})`, createContext({}));
}

/** Compare by value: results from another context have other prototypes. */
function assertSameResult(actual, expected) {
  assert.equal(JSON.stringify(actual), JSON.stringify(expected));
}

const strip = (out) => out.replace(/^warning:.*\n/, '');
const LIST = ['a', 'b'];
const KNOWN = new Set(LIST);
const isKnown = (name) => KNOWN.has(name) || name === PREFIX + 'c';
const PREFIX = 's3://';
const countdown = (n) => (n > 0 ? [n, ...countdown(n - 1)] : []);

describe('inlineClosure', () => {
  it('returns a function that needs nothing as it is', () => {
    const fn = (out) => JSON.parse(out).map((name) => ({ name }));
    assert.equal(inlineClosure(fn), fn.toString());
  });

  it('declares the helpers a function uses, and theirs', () => {
    const fn = function (out) {
      return strip(out).split('\n').filter(isKnown);
    };
    const source = inlineClosure(fn);
    const out = 'warning: x\na\nz\ns3://c';
    assertSameResult(isolated(source)(out), ['a', 's3://c']);
  });

  it('reads the value a factory was called with', () => {
    const suffixed = ({ suffix } = {}) => (out) => out + (suffix ?? '');
    assert.equal(isolated(inlineClosure(suffixed({ suffix: ':' })))('a'), 'a:');
    assert.equal(isolated(inlineClosure(suffixed()))('a'), 'a');
  });

  it('reads values as they are once the module has run', () => {
    const table = {};
    const fn = (key) => table[key];
    table.a = /x\/y/gi;
    assert.equal(isolated(inlineClosure(fn))('a').source, 'x\\/y');
  });

  it('keeps a name of the helper apart from the same name in the function', () => {
    const n = 'outer';
    const helper = () => n;
    const fn = (out) => {
      const inner = ((n) => n + helper())(out);
      return inner;
    };
    assert.equal(isolated(inlineClosure(fn))('a '), 'a outer');
  });

  it('supports a function that assigns to a variable of its module', () => {
    let calls = 0;
    const fn = (out) => out + ++calls;
    assert.equal(isolated(inlineClosure(fn))('a'), 'a1');
  });

  it('keeps two names of one object together', () => {
    const found = new Map();
    const collect = (out) => found.set(out, true);
    const list = (names) => (out) => {
      collect(out);
      return [...names.keys()];
    };
    assert.deepEqual([...isolated(inlineClosure(list(found)))('a')], ['a']);
  });

  it('supports a helper that calls itself', () => {
    const fn = (out) => countdown(Number(out));
    assertSameResult(isolated(inlineClosure(fn))('3'), [3, 2, 1]);
  });

  it('keeps the number of parameters, which decides about caching', () => {
    assert.match(inlineClosure((out) => strip(out)), /^\(\$0\)=>\{/);
    assert.match(inlineClosure((out, tokens) => strip(out) + tokens), /^\(\$0,\$1\)=>\{/);
  });

  it('gives up on what has no source or is too large to repeat', () => {
    const native = Math.max.bind(null, 1);
    class Parser {}
    const library = 'x'.repeat(20_000);
    const cyclic = {};
    cyclic.self = cyclic;
    assert.equal(inlineClosure((out) => native(out)), null);
    assert.equal(inlineClosure((out) => new Parser(out)), null);
    assert.equal(inlineClosure((out) => out + library), null);
    assert.equal(inlineClosure((out) => cyclic[out]), null);
    assert.equal(inlineClosure((...args) => strip(args[0])), null);
  });
});

function sources(node, kind, found = new Set()) {
  if (Array.isArray(node)) node.forEach((item) => sources(item, kind, found));
  else if (node && typeof node === 'object') {
    if (node.js_runtime?.kind === kind) found.add(node.js_runtime.source);
    Object.values(node).forEach((value) => sources(value, kind, found));
  }
  return [...found];
}

describe('converted generators bring their helpers along', () => {
  it('post_process: `snaplet` parses its table', async () => {
    const { spec } = await convertSingleSpec('snaplet');
    for (const source of sources(spec, 'post_process')) {
      assert.doesNotThrow(() => isolated(source)('', []), source);
    }
  });

  it('post_process: `tailscale file cp` ends hosts with a colon', async () => {
    const { spec } = await convertSingleSpec('tailscale');
    const peers = JSON.stringify({ Peer: { k: { DNSName: 'host.ts.net', HostName: 'h', OS: 'linux' } } });
    const names = sources(spec, 'post_process').map((source) => isolated(source)(peers)[0].name);
    assert.deepEqual(names.sort(), ['host', 'host:']);
  });

  it('custom: `ssh` gets its own `c`, not the AWS helper of that name', async () => {
    const { spec } = await convertSingleSpec('ssh');
    const run = async ({ args }) => ({
      stdout: args[0].endsWith('known_hosts') ? 'example.com ssh-ed25519 AAAA' : 'Host box\n  User me\n',
    });
    const context = { environmentVariables: { HOME: '/home/me' } };
    const found = [];
    for (const source of sources(spec, 'custom')) {
      found.push(...(await isolated(source)(['ssh', ''], run, context)));
    }
    assert.deepEqual(found.map((s) => s.name).sort(), ['box', 'example.com']);
  });

  it('token_only: values are listed when no command has to run', async () => {
    const { spec } = await convertSingleSpec('dd');
    const lists = await Promise.all(sources(spec, 'token_only').map((source) => isolated(source)([])));
    assert.ok(lists.flat().some((s) => s.name === 'ascii'));
  });

  it('script_function: `docker compose` lists services of the file it is given', async () => {
    const { spec } = await convertSingleSpec('docker-compose');
    const commands = sources(spec, 'script_function').map((source) =>
      isolated(source)(['docker-compose', '-f', 'dev.yml', 'up', '']).join(' '),
    );
    assert.deepEqual(commands.sort(), [
      'docker-compose -f dev.yml config --profiles',
      'docker-compose -f dev.yml config --services',
    ]);
  });

  it('script_function: not started when the output needs JavaScript to be read', async () => {
    const { spec } = await convertSingleSpec('just');
    assert.deepEqual(sources(spec, 'script_function'), []);
  });

  it('no committed spec runs JavaScript with an undefined name', async () => {
    const specs = new URL('../../../specs/', import.meta.url);
    const missing = new Set();
    for (const file of (await readdir(specs)).filter((name) => name.endsWith('.json'))) {
      const spec = JSON.parse(await readFile(new URL(file, specs), 'utf8'));
      for (const source of ['post_process', 'custom'].flatMap((kind) => sources(spec, kind))) {
        for (const ref of analyzeGenerator(source).fig_api_refs) {
          if (ref.kind === 'free') missing.add(`${file}: ${ref.name} in ${source.slice(0, 80)}`);
        }
      }
    }
    assert.deepEqual([...missing], []);
  });
});
