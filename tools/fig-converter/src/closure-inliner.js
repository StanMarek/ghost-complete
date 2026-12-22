/**
 * closure-inliner.js
 *
 * Makes a generator function from a Fig bundle run on its own.
 *
 * `fn.toString()` is only the function's own text. The helpers, constants and
 * factory parameters it uses stay behind in the module, under names the
 * minifier picks anew for every file, so the text alone throws a
 * ReferenceError, or calls something else that happens to have that name.
 *
 * The converter has the loaded function, so the values are read from its
 * closure through V8's inspector, the way a debugger shows them, and written
 * out as declarations around it:
 *
 *   function(e){let t=D(e);…}
 *   → ($0)=>{let D=(e=>…);return(function(e){let t=D(e);…})($0)}
 *
 * Reading values rather than the module's text covers what the text doesn't
 * say: what a factory was called with, and objects filled in after they were
 * declared.
 */

import { Session } from 'node:inspector';
import { parse } from '@babel/parser';
import traverseModule from '@babel/traverse';

const traverse = traverseModule.default ?? traverseModule;

/**
 * The declarations are repeated for every generator that needs them. Whatever
 * is larger than this is a library, such as a YAML parser.
 */
const MAX_DECLARATIONS_LENGTH = 8 * 1024;

/** Thrown for values that can't be written out as source. */
class NotInlinable extends Error {}

/**
 * @param {Function} fn - a function of a loaded spec
 * @returns {string|null} source that evaluates to an equivalent function
 *   without the module around it, or null when that can't be written
 */
export function inlineClosure(fn) {
  const declarations = new Map();
  let params;
  try {
    params = declareNamesUsedBy(fn, declarations);
  } catch (err) {
    if (err instanceof NotInlinable) return null;
    throw err;
  }
  if (declarations.size === 0) return fn.toString();
  if (params.some((param) => param.type === 'RestElement')) return null;

  // The engine reads from the parameter list whether a result depends on the
  // command line, so the wrapper takes as many as the function does.
  const args = params.map((_, i) => `$${i}`).join(',');
  // `let`, because some functions keep state in the module and assign to it.
  const variables = [...declarations].map(([name, { source }]) => `${name}=${source}`).join(',');
  if (variables.length > MAX_DECLARATIONS_LENGTH) return null;
  return `(${args})=>{let ${variables};return(${fn})(${args})}`;
}

/**
 * Add what `fn` needs from its closure to `declarations`, and what that needs
 * in turn. Returns the function's parameters.
 */
function declareNamesUsedBy(fn, declarations) {
  const { params, unboundNames } = parseFunction(fn.toString());
  for (const [name, value] of readClosure(fn, unboundNames)) {
    const known = declarations.get(name);
    if (known) {
      // Helpers from different scopes can use one name for different things.
      if (!Object.is(known.value, value)) throw new NotInlinable(name);
      continue;
    }
    // Two names of one object, which a helper may fill through either.
    const alias = [...declarations].find(([, other]) => isObject(value) && other.value === value);
    if (alias) {
      declarations.set(name, { value, source: alias[0] });
      continue;
    }
    // Entered first, so that a helper calling itself finds the entry.
    const declaration = { value, source: '' };
    declarations.set(name, declaration);
    declaration.source = toSource(value, declarations, new Set());
  }
  return params;
}

function isObject(value) {
  return typeof value === 'object' && value !== null;
}

function parseFunction(source) {
  let program;
  try {
    program = parse(`(${source})`, { sourceType: 'module' });
  } catch {
    // Method shorthand and native functions.
    throw new NotInlinable(source);
  }
  const node = program.program.body[0].expression;
  if (!/^(Arrow)?FunctionExpression$/.test(node.type)) throw new NotInlinable(source);
  let unboundNames;
  traverse(program, {
    Program(path) {
      unboundNames = Object.keys(path.scope.globals);
      path.stop();
    },
  });
  return { params: node.params, unboundNames };
}

function toSource(value, declarations, ancestors) {
  switch (typeof value) {
    case 'string':
      return JSON.stringify(value);
    case 'undefined':
      return 'void 0';
    case 'number':
    case 'boolean':
      return String(value);
    case 'symbol':
      return `Symbol(${JSON.stringify(value.description)})`;
    case 'function':
      declareNamesUsedBy(value, declarations);
      return `(${value})`;
    case 'object':
      break;
    default:
      throw new NotInlinable(typeof value);
  }
  if (value === null) return 'null';
  if (value instanceof RegExp) return String(value);
  if (ancestors.has(value)) throw new NotInlinable('cyclic value');

  const within = new Set(ancestors).add(value);
  const list = (items) => [...items].map((item) => toSource(item, declarations, within)).join(',');
  if (Array.isArray(value)) return `[${list(value)}]`;
  if (value instanceof Set) return `new Set([${list(value)}])`;
  if (value instanceof Map) return `new Map([${list(value)}])`;
  if (Object.getPrototypeOf(value) !== Object.prototype) throw new NotInlinable('class instance');
  const entries = Object.entries(value).map(
    ([key, item]) => `${JSON.stringify(key)}:${toSource(item, declarations, within)}`,
  );
  return `{${entries.join(',')}}`;
}

let session = null;

/** Send a command to the inspector, which answers before `post` returns. */
function inspect(method, params) {
  if (!session) {
    session = new Session();
    session.connect();
  }
  let error;
  let result;
  session.post(method, params, (err, res) => {
    error = err;
    result = res;
  });
  if (error) throw new Error(`inspector: ${method}: ${error.message}`);
  if (result.exceptionDetails) throw new Error(`inspector: ${result.exceptionDetails.text}`);
  return result;
}

/** Where values pass between this module and the inspector. */
const exchange = { fn: null, value: null };
const EXCHANGE = 'ghost-complete.closure-inliner';
globalThis[Symbol.for(EXCHANGE)] = exchange;

/**
 * Look `names` up in the scopes around `fn`. Those that are in none of them
 * are globals, and left out.
 */
function readClosure(fn, names) {
  if (names.length === 0) return [];
  exchange.fn = fn;
  const { objectId } = inspect('Runtime.evaluate', {
    expression: `globalThis[Symbol.for(${JSON.stringify(EXCHANGE)})].fn`,
  }).result;
  const { internalProperties } = inspect('Runtime.getProperties', { objectId });
  const chain = internalProperties?.find((property) => property.name === '[[Scopes]]');
  if (!chain) throw new Error('inspector: a function has no [[Scopes]]');

  // Innermost first. The global scope and that of scripts are shared by all
  // code, so names found there need no declaration.
  const variables = properties(chain.value.objectId)
    .filter(({ name, value }) => /^\d+$/.test(name) && !/^(Global|Script)$/.test(value.description))
    .flatMap((scope) => properties(scope.value.objectId));

  return names.flatMap((name) => {
    const variable = variables.find((candidate) => candidate.name === name);
    return variable ? [[name, fetchValue(objectId, variable.value)]] : [];
  });
}

function properties(objectId) {
  return inspect('Runtime.getProperties', { objectId, ownProperties: true }).result;
}

/** The value itself behind the inspector's description of it. */
function fetchValue(contextObjectId, { objectId, unserializableValue, value }) {
  const argument = objectId ? { objectId } : unserializableValue ? { unserializableValue } : { value };
  inspect('Runtime.callFunctionOn', {
    objectId: contextObjectId,
    functionDeclaration: 'function (key, value) { globalThis[Symbol.for(key)].value = value; }',
    arguments: [{ value: EXCHANGE }, argument],
  });
  return exchange.value;
}
