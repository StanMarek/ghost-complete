/**
 * filepaths-helper.js
 *
 * Recognises generators built by `filepaths({...})` / `folders()` from
 * `@fig/autocomplete-generators` and recovers the options they were built
 * with.
 *
 * The helper returns `{ custom, trigger, getQueryTerm }`, where `custom` is a
 * closure over its options that runs `ls` and filters the output. The options
 * are not visible in the function's source, so it can't be converted by
 * reading it. Instead the closure is run once against a fake listing: the
 * filter looks each name up in its `equals` and `extensions` sets and matches
 * it against `matches`, so a probe that records those lookups reads the
 * options back exactly.
 */

const FILE = 'probe.gcprobe';
const FOLDER = 'gcprobe/';
const CWD = '/gc-probe-cwd';

/**
 * Some specs pass `equals` a string instead of an array. The helper turns that
 * into a set of its characters, which matches no file, so these completions
 * were broken in Fig as well. Keyed by the characters in the order they first
 * appear.
 */
const EQUALS_PASSED_AS_STRING = new Map([
  ['Cargo.tml', 'Cargo.toml'],
  ['nuget.cofi', 'nuget.config'],
]);

/** Cheap source check, so that only this helper's closures are ever run. */
export function isFilepathsHelper(fn) {
  if (typeof fn !== 'function') return false;
  const source = fn.toString();
  return (
    source.includes('getCurrentInsertedDirectory') &&
    source.includes('-1ApL') &&
    source.includes('templateType')
  );
}

/**
 * @param {Function} custom - a generator's `custom` function
 * @returns {Promise<object|null>} a `{ template, path_filter? }` generator, or
 *   null when `custom` is not the helper or its options can't be represented
 */
export async function recoverFilepathsGenerator(custom) {
  if (!isFilepathsHelper(custom)) return null;

  let cwd;
  let matches = null;
  const lookups = [];

  // A name that reports the regex it is matched against.
  const probeName = (text) => {
    const name = new String(text);
    name.match = (pattern) => {
      matches = pattern;
      return null;
    };
    return name;
  };

  // The filter runs synchronously once `ls` output is split, so the Set hook
  // is only installed from then until the closure settles.
  const originalHas = Set.prototype.has;
  const stdout = {
    split() {
      Set.prototype.has = function (value) {
        lookups.push({ set: this, value: String(value) });
        return originalHas.call(this, value);
      };
      return [probeName(FILE), probeName(FOLDER)];
    },
  };

  let suggestions;
  try {
    suggestions = await custom(
      [''],
      async (command) => {
        cwd = command.cwd;
        return { stdout };
      },
      { currentWorkingDirectory: CWD, searchTerm: '', environmentVariables: {} },
    );
  } finally {
    Set.prototype.has = originalHas;
  }

  // A fixed `rootDirectory` lists somewhere other than the working directory,
  // which the template can't express.
  if (cwd !== `${CWD}/`) return null;

  const setFor = (value) => lookups.find((lookup) => lookup.value === value)?.set;
  let equals = [...(setFor(FILE) ?? [])].map(String);
  if (equals.length > 1 && equals.every((name) => name.length === 1)) {
    const intended = EQUALS_PASSED_AS_STRING.get(equals.join(''));
    if (!intended) return null;
    equals = [intended];
  }
  equals.sort();
  const extensions = [...(setFor('gcprobe') ?? [])]
    .map((extension) => String(extension).replace(/^\./, ''))
    .sort();

  const names = suggestions.map((suggestion) => String(suggestion.name));
  const showsFolders = names.includes(FOLDER);
  const filtered = equals.length > 0 || extensions.length > 0 || matches !== null;

  // Unfiltered: what is listed depends only on `showFolders`.
  if (!filtered) {
    if (!names.includes(FILE)) return showsFolders ? { template: 'folders' } : null;
    return showsFolders
      ? { template: 'filepaths' }
      : { template: 'filepaths', path_filter: { folders: false } };
  }

  const filter = {};
  if (extensions.length > 0) filter.extensions = extensions;
  if (equals.length > 0) filter.equals = equals;
  if (matches !== null) {
    const pattern = toRustPattern(matches);
    if (pattern === null) return null;
    filter.matches = pattern;
  }
  if (!showsFolders) filter.folders = false;
  return { template: 'filepaths', path_filter: filter };
}

/** Rust's regex crate has no lookaround or backreferences. */
function toRustPattern(pattern) {
  const regex = pattern instanceof RegExp ? pattern : new RegExp(pattern);
  if (/\(\?<?[=!]|\\[1-9]|\\k</.test(regex.source)) return null;
  const flags = [...regex.flags].filter((flag) => 'ims'.includes(flag)).join('');
  // JS escapes `/` in a source; Rust accepts that too.
  return flags ? `(?${flags})${regex.source}` : regex.source;
}

/**
 * Replace every `filepaths()` / `folders()` generator in a loaded Fig spec
 * with the equivalent template generator, in place. Runs before the
 * synchronous static conversion because reading the options back is async.
 */
export async function replaceFilepathsGenerators(spec, seen = new Set()) {
  if (!spec || typeof spec !== 'object' || seen.has(spec)) return;
  seen.add(spec);

  if (Array.isArray(spec)) {
    for (const item of spec) await replaceFilepathsGenerators(item, seen);
    return;
  }

  if (spec.generators) {
    const list = Array.isArray(spec.generators) ? spec.generators : [spec.generators];
    const replaced = [];
    for (const generator of list) {
      replaced.push((await recoverFilepathsGenerator(generator?.custom)) ?? generator);
    }
    spec.generators = replaced;
  }
  for (const key of ['subcommands', 'options', 'args']) {
    await replaceFilepathsGenerators(spec[key], seen);
  }
}
