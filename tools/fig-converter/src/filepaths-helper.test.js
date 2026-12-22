import { test } from 'node:test';
import assert from 'node:assert/strict';
import { createRequire } from 'node:module';
import {
  isFilepathsHelper,
  recoverFilepathsGenerator,
  replaceFilepathsGenerators,
} from './filepaths-helper.js';
import { convertSingleSpec } from './index.js';

// The published helper itself: these tests must break if its shape changes.
const require = createRequire(import.meta.url);
const { filepaths, folders } = require('@fig/autocomplete-generators');

const recover = (generator) => recoverFilepathsGenerator(generator.custom);

test('reads extensions back, sorted and without leading dots', async () => {
  assert.deepEqual(await recover(filepaths({ extensions: ['mjs', '.js', 'cjs'] })), {
    template: 'filepaths',
    path_filter: { extensions: ['cjs', 'js', 'mjs'] },
  });
});

test('reads equals and matches back', async () => {
  assert.deepEqual(
    await recover(filepaths({ equals: ['Makefile'], extensions: ['mk'], matches: /^a.*z$/i })),
    {
      template: 'filepaths',
      path_filter: { extensions: ['mk'], equals: ['Makefile'], matches: '(?i)^a.*z$' },
    },
  );
});

test('an unfiltered helper is the plain template', async () => {
  assert.deepEqual(await recover(filepaths()), { template: 'filepaths' });
  assert.deepEqual(await recover(filepaths), { template: 'filepaths' });
  assert.deepEqual(await recover(folders()), { template: 'folders' });
});

test('folders are left out when the helper leaves them out', async () => {
  const expected = { template: 'filepaths', path_filter: { extensions: ['js'], folders: false } };
  assert.deepEqual(await recover(filepaths({ extensions: ['js'], showFolders: 'never' })), expected);
  assert.deepEqual(await recover(filepaths({ extensions: ['js'], filterFolders: true })), expected);
  assert.deepEqual(await recover(filepaths({ showFolders: 'never' })), {
    template: 'filepaths',
    path_filter: { folders: false },
  });
});

test('options the template cannot express are declined', async () => {
  assert.equal(await recover(filepaths({ rootDirectory: '/etc' })), null);
  assert.equal(await recover(filepaths({ matches: /(?<!x)y/ })), null);
});

test('a known `equals` string is read as the file name it was meant to be', async () => {
  assert.deepEqual(await recover(filepaths({ equals: 'Cargo.toml' })), {
    template: 'filepaths',
    path_filter: { equals: ['Cargo.toml'] },
  });
  assert.deepEqual(await recover(filepaths({ equals: 'nuget.config' })), {
    template: 'filepaths',
    path_filter: { equals: ['nuget.config'] },
  });
  assert.equal(await recover(filepaths({ equals: 'unknown.txt' })), null);
});

test('other custom generators are never run', async () => {
  let ran = false;
  const custom = async () => {
    ran = true;
    return [];
  };
  assert.equal(isFilepathsHelper(custom), false);
  assert.equal(await recoverFilepathsGenerator(custom), null);
  assert.equal(ran, false);
});

test('Set.prototype.has is restored after a probe', async () => {
  const before = Set.prototype.has;
  await recover(filepaths({ extensions: ['js'] }));
  assert.equal(Set.prototype.has, before);
});

test('replaces helpers anywhere in a spec and keeps their siblings', async () => {
  const other = { script: ['ls'] };
  const spec = {
    name: 'x',
    subcommands: [
      { name: 'run', options: [{ name: '-f', args: { generators: [other, filepaths({ extensions: ['a'] })] } }] },
    ],
  };
  await replaceFilepathsGenerators(spec);
  assert.deepEqual(spec.subcommands[0].options[0].args.generators, [
    other,
    { template: 'filepaths', path_filter: { extensions: ['a'] } },
  ]);
});

test('node completes script files (#217)', async () => {
  const { spec } = await convertSingleSpec('node');
  assert.deepEqual(spec.args.generators, [
    { template: 'filepaths', path_filter: { extensions: ['cjs', 'js', 'mjs'] } },
  ]);
});
