import { describe, it } from 'node:test';
import assert from 'node:assert/strict';
import { convertSpec } from './static-converter.js';

describe('convertSpec', () => {
  it('converts a minimal spec with name and description', () => {
    const result = convertSpec({
      name: 'mycommand',
      description: 'A test command',
    });
    assert.deepStrictEqual(result, {
      name: 'mycommand',
      description: 'A test command',
    });
  });

  it('throws on invalid input', () => {
    assert.throws(() => convertSpec(null), /Invalid spec/);
    assert.throws(() => convertSpec('string'), /Invalid spec/);
  });

  it('normalizes array name to first element', () => {
    const result = convertSpec({
      name: ['mycommand', 'mc'],
      description: 'Test',
    });
    assert.equal(result.name, 'mycommand');
  });

  it('converts subcommands recursively', () => {
    const result = convertSpec({
      name: 'git',
      description: 'VCS',
      subcommands: [
        {
          name: 'remote',
          description: 'Manage remotes',
          subcommands: [
            {
              name: 'add',
              description: 'Add a remote',
              args: [
                { name: 'name', description: 'Remote name' },
                { name: 'url', description: 'Remote URL' },
              ],
            },
          ],
        },
      ],
    });
    assert.equal(result.subcommands.length, 1);
    assert.equal(result.subcommands[0].name, 'remote');
    assert.equal(result.subcommands[0].subcommands.length, 1);
    assert.equal(result.subcommands[0].subcommands[0].name, 'add');
    assert.equal(result.subcommands[0].subcommands[0].args.length, 2);
  });

  it('keeps the other names of a subcommand as aliases', () => {
    const { subcommands } = convertSpec({
      name: 'npm',
      subcommands: [
        { name: ['install', 'i', , 'add'] },
        { name: ['update'] },
        { name: 'ls' },
        { name: 'recursive', subcommands: [{ name: ['run', 'run-script'] }] },
      ],
    });
    assert.deepStrictEqual(subcommands, [
      { name: 'install', aliases: ['i', 'add'] },
      { name: 'update' },
      { name: 'ls' },
      { name: 'recursive', subcommands: [{ name: 'run', aliases: ['run-script'] }] },
    ]);
  });

  it('drops an alias that a sibling already uses', () => {
    const { subcommands } = convertSpec({
      name: 'tool',
      subcommands: [
        { name: ['remove', 'rm', 'delete'] },
        { name: ['purge', 'rm'] },
        { name: 'delete' },
      ],
    });
    assert.deepStrictEqual(subcommands, [
      { name: 'remove', aliases: ['rm'] },
      { name: 'purge' },
      { name: 'delete' },
    ]);
  });

  it('converts options with array names', () => {
    const result = convertSpec({
      name: 'test',
      options: [
        { name: ['-v', '--verbose'], description: 'Verbose output' },
        { name: '--quiet', description: 'Quiet mode' },
      ],
    });
    assert.deepStrictEqual(result.options[0].name, ['-v', '--verbose']);
    assert.deepStrictEqual(result.options[1].name, ['--quiet']);
  });

  it('keeps how options interact and insert', () => {
    const { options } = convertSpec({
      name: 'git',
      options: [
        { name: '-v', isRepeatable: 3 },
        { name: '-e', isRepeatable: true },
        { name: '-q', isRepeatable: false, exclusiveOn: ['-v'], dependsOn: [] },
        { name: '--squash', dependsOn: ['--merge'], hidden: true },
        { name: ['-f', '--force'], isDangerous: true, insertValue: '--force' },
        { name: ['-m', '--message'], insertValue: "-m '{cursor}'", args: { name: 'msg' } },
        { name: '--color', requiresSeparator: true, args: { name: 'when' } },
        { name: '--define', requiresSeparator: ':', args: { name: 'kv' } },
        { name: '--equals', requiresEquals: true, args: { name: 'x' } },
        { name: '--no-arg', requiresSeparator: true },
      ],
    });
    assert.deepStrictEqual(options, [
      { name: ['-v'], is_repeatable: 3 },
      { name: ['-e'], is_repeatable: true },
      { name: ['-q'], exclusive_on: ['-v'] },
      { name: ['--squash'], hidden: true, depends_on: ['--merge'] },
      { name: ['-f', '--force'], is_dangerous: true },
      { name: ['-m', '--message'], insert_value: "-m '{cursor}'", args: { name: 'msg' } },
      { name: ['--color'], args: { name: 'when' }, requires_separator: '=' },
      { name: ['--define'], args: { name: 'kv' }, requires_separator: ':' },
      { name: ['--equals'], args: { name: 'x' }, requires_separator: '=' },
      { name: ['--no-arg'] },
    ]);
  });

  it('keeps listing fields of subcommands and suggestions', () => {
    const result = convertSpec({
      name: 'tool',
      subcommands: [{ name: 'wipe', isDangerous: true, hidden: true, insertValue: 'wipe {cursor}' }],
      args: { suggestions: [{ name: 'alias.*', insertValue: 'alias.{cursor}', hidden: false }, { name: 'go', insertValue: 'run\n' }, { name: 'enter', insertValue: '\n' }] },
    });
    assert.deepStrictEqual(result, {
      name: 'tool',
      subcommands: [
        { name: 'wipe', insert_value: 'wipe {cursor}', is_dangerous: true, hidden: true },
      ],
      args: { suggestions: [{ name: 'alias.*', insert_value: 'alias.{cursor}' }, { name: 'go', insert_value: 'run' }, { name: 'enter' }] },
    });
  });

  it('converts option with args', () => {
    const result = convertSpec({
      name: 'test',
      options: [
        {
          name: '--output',
          description: 'Output file',
          args: { name: 'path', template: 'filepaths' },
        },
      ],
    });
    assert.equal(result.options[0].args.name, 'path');
    assert.equal(result.options[0].args.template, 'filepaths');
  });

  it('converts template field on args', () => {
    const result = convertSpec({
      name: 'ls',
      args: { name: 'path', template: ['filepaths', 'folders'] },
    });
    assert.deepStrictEqual(result.args.template, ['filepaths', 'folders']);
  });

  it('converts args as single object (not wrapped in array)', () => {
    const result = convertSpec({
      name: 'cat',
      args: { name: 'file', template: 'filepaths' },
    });
    // Single arg should stay as single object, not be wrapped in array
    assert.equal(result.args.name, 'file');
    assert.equal(result.args.template, 'filepaths');
  });

  it('converts args as array', () => {
    const result = convertSpec({
      name: 'cp',
      args: [
        { name: 'source', template: 'filepaths' },
        { name: 'dest', template: 'filepaths' },
      ],
    });
    assert.equal(result.args.length, 2);
    assert.equal(result.args[0].name, 'source');
    assert.equal(result.args[1].name, 'dest');
  });

  it('marks args that are a command', () => {
    const { args } = convertSpec({
      name: 'wrap',
      args: [
        { name: 'cmd', isCommand: true },
        { name: 'php', loadSpec: 'php' },
        { name: 'inline', loadSpec: { name: 'x' } },
        { name: 'not', isCommand: false },
      ],
    });
    assert.deepStrictEqual(args, [
      { name: 'cmd', is_command: true },
      { name: 'php', is_command: true },
      { name: 'inline' },
      { name: 'not' },
    ]);
  });

  it('preserves isVariadic and isOptional on args', () => {
    const result = convertSpec({
      name: 'echo',
      args: { name: 'text', isVariadic: true, isOptional: true },
    });
    assert.equal(result.args.isVariadic, true);
    assert.equal(result.args.isOptional, true);
  });

  it('converts static suggestions', () => {
    const result = convertSpec({
      name: 'test',
      args: {
        name: 'level',
        suggestions: [
          'debug',
          { name: 'info', description: 'Information level' },
          { name: ['warn', 'warning'], description: 'Warning level' },
        ],
      },
    });
    assert.deepStrictEqual(result.args.suggestions, [
      { name: 'debug' },
      { name: 'info', description: 'Information level' },
      { name: 'warn', description: 'Warning level' },
    ]);
  });

  it('converts generators with template', () => {
    const result = convertSpec({
      name: 'test',
      args: {
        name: 'file',
        generators: { template: 'filepaths' },
      },
    });
    assert.deepStrictEqual(result.args.generators, [
      { template: 'filepaths' },
    ]);
  });

  it('converts generators with script array', () => {
    const result = convertSpec({
      name: 'test',
      args: {
        name: 'pkg',
        generators: {
          script: ['brew', 'list', '-1'],
          postProcess: (out) => out.split('\n'),
        },
      },
    });
    assert.deepStrictEqual(result.args.generators[0].script, [
      'brew',
      'list',
      '-1',
    ]);
    assert.equal(typeof result.args.generators[0]._postProcessSource, 'string');
  });

  it('converts generators with script string (splits on spaces)', () => {
    const result = convertSpec({
      name: 'test',
      args: {
        name: 'branch',
        generators: {
          script: 'git branch --no-color',
          postProcess: (out) => out.split('\n'),
        },
      },
    });
    assert.deepStrictEqual(result.args.generators[0].script, [
      'git',
      'branch',
      '--no-color',
    ]);
  });

  it('marks script-as-function generators', () => {
    const result = convertSpec({
      name: 'test',
      args: {
        name: 'thing',
        generators: {
          script: (tokens) => ['cmd', tokens[0]],
          postProcess: (out) => out.split('\n'),
        },
      },
    });
    assert.equal(result.args.generators[0]._scriptFunction, true);
    assert.equal(typeof result.args.generators[0]._scriptSource, 'string');
  });

  it('marks custom generators', () => {
    const result = convertSpec({
      name: 'test',
      args: {
        name: 'thing',
        generators: {
          custom: async (tokens, exec) => [],
        },
      },
    });
    assert.equal(result.args.generators[0]._custom, true);
  });

  it('converts splitOn generators', () => {
    const result = convertSpec({
      name: 'test',
      args: {
        name: 'item',
        generators: {
          script: ['some', 'cmd'],
          splitOn: '\n',
        },
      },
    });
    assert.deepStrictEqual(result.args.generators[0].script, ['some', 'cmd']);
    assert.equal(result.args.generators[0]._splitOn, '\n');
  });

  it('converts cache configuration', () => {
    const result = convertSpec({
      name: 'test',
      args: {
        name: 'item',
        generators: {
          script: ['brew', 'list'],
          cache: { ttl: 60000, cacheByDirectory: true },
          postProcess: (out) => out.split('\n'),
        },
      },
    });
    assert.deepStrictEqual(result.args.generators[0].cache, {
      ttl_seconds: 60,
      cache_by_directory: true,
    });
  });

  it('preserves loadSpec reference on subcommands', () => {
    const result = convertSpec({
      name: 'aws',
      subcommands: [
        {
          name: 's3',
          description: 'S3 commands',
          loadSpec: 'aws/s3',
        },
      ],
    });
    assert.equal(result.subcommands[0]._loadSpec, 'aws/s3');
  });

  it('strips icons from suggestions', () => {
    const result = convertSpec({
      name: 'test',
      args: {
        name: 'item',
        suggestions: [
          { name: 'foo', description: 'A foo', icon: 'fig://icon?type=box' },
        ],
      },
    });
    assert.equal(result.args.suggestions[0].icon, undefined);
  });

  it('filters out null subcommands/options', () => {
    const result = convertSpec({
      name: 'test',
      subcommands: [null, undefined, { name: 'valid' }],
      options: [null, { name: '--flag', description: 'ok' }],
    });
    assert.equal(result.subcommands.length, 1);
    assert.equal(result.options.length, 1);
  });

  it('handles multiple generators on a single arg', () => {
    const result = convertSpec({
      name: 'test',
      args: {
        name: 'item',
        generators: [
          { script: ['brew', 'formulae'], postProcess: (out) => out.split('\n') },
          { script: ['brew', 'casks'], postProcess: (out) => out.split('\n') },
        ],
      },
    });
    assert.equal(result.args.generators.length, 2);
    assert.deepStrictEqual(result.args.generators[0].script, ['brew', 'formulae']);
    assert.deepStrictEqual(result.args.generators[1].script, ['brew', 'casks']);
  });

  it('copies subcommand priority through', () => {
    const result = convertSpec({
      name: 'git',
      subcommands: [
        { name: 'checkout', description: 'switch', priority: 90 },
        { name: 'log', description: 'history' },
      ],
    });
    assert.equal(result.subcommands[0].priority, 90);
    assert.equal(result.subcommands[1].priority, undefined);
  });

  it('copies option priority through', () => {
    const result = convertSpec({
      name: 'git',
      options: [
        { name: '--force', description: 'force', priority: 5 },
        { name: '--verbose', description: 'verbose' },
      ],
    });
    assert.equal(result.options[0].priority, 5);
    assert.equal(result.options[1].priority, undefined);
  });

  it('preserves subcommand priority: 0 as a valid value', () => {
    // typeof 0 === 'number' is true, so priority 0 must pass through
    // (not be filtered as falsy). 0 is a meaningful "lowest" priority.
    const result = convertSpec({
      name: 'git',
      subcommands: [{ name: 'never', description: 'low priority', priority: 0 }],
    });
    assert.equal(result.subcommands[0].priority, 0);
  });

  it('skips non-numeric subcommand priority', () => {
    // The typeof === 'number' guard in convertSubcommand must drop
    // string and null priorities — only true JS numbers pass through.
    const stringResult = convertSpec({
      name: 'git',
      subcommands: [{ name: 'foo', description: 'x', priority: '95' }],
    });
    assert.equal(stringResult.subcommands[0].priority, undefined);

    const nullResult = convertSpec({
      name: 'git',
      subcommands: [{ name: 'foo', description: 'x', priority: null }],
    });
    assert.equal(nullResult.subcommands[0].priority, undefined);
  });

  it('passes out-of-range subcommand priority through (caller validates)', () => {
    // Contract: the converter only checks `typeof === 'number'`. Range
    // validation belongs to Priority::deserialize in
    // crates/gc-suggest/src/priority.rs — out-of-range values are clamped
    // to 0..=100 on both ends. Negative and >100 values therefore
    // round-trip unchanged here.
    const negative = convertSpec({
      name: 'git',
      subcommands: [{ name: 'foo', description: 'x', priority: -5 }],
    });
    assert.equal(negative.subcommands[0].priority, -5);

    const oversized = convertSpec({
      name: 'git',
      subcommands: [{ name: 'foo', description: 'x', priority: 300 }],
    });
    assert.equal(oversized.subcommands[0].priority, 300);
  });

  it('preserves option priority: 0 as a valid value', () => {
    // typeof 0 === 'number' is true, so priority 0 must pass through
    // (not be filtered as falsy). 0 is a meaningful "lowest" priority.
    const result = convertSpec({
      name: 'git',
      options: [{ name: '--low', description: 'low priority', priority: 0 }],
    });
    assert.equal(result.options[0].priority, 0);
  });

  it('skips non-numeric option priority', () => {
    // The typeof === 'number' guard in convertOption must drop
    // string and null priorities — only true JS numbers pass through.
    const stringResult = convertSpec({
      name: 'git',
      options: [{ name: '--flag', description: 'x', priority: '5' }],
    });
    assert.equal(stringResult.options[0].priority, undefined);

    const nullResult = convertSpec({
      name: 'git',
      options: [{ name: '--flag', description: 'x', priority: null }],
    });
    assert.equal(nullResult.options[0].priority, undefined);
  });

  it('passes out-of-range option priority through (caller validates)', () => {
    // Contract: the converter only checks `typeof === 'number'`. Range
    // validation belongs to Priority::deserialize in
    // crates/gc-suggest/src/priority.rs — out-of-range values are clamped
    // to 0..=100 on both ends. Negative and >100 values therefore
    // round-trip unchanged here.
    const negative = convertSpec({
      name: 'git',
      options: [{ name: '--flag', description: 'x', priority: -5 }],
    });
    assert.equal(negative.options[0].priority, -5);

    const oversized = convertSpec({
      name: 'git',
      options: [{ name: '--flag', description: 'x', priority: 300 }],
    });
    assert.equal(oversized.options[0].priority, 300);
  });
});
