use vorpal_language::SupportLang;

mod common;

const JAVASCRIPT_RULES: &str = include_str!("../src/default_rules/javascript.yml");

#[test]
fn extracts_javascript_outline_from_es_module_code() {
  common::assert_outline_snapshot(
    SupportLang::JavaScript,
    JAVASCRIPT_RULES,
    r#"
import fs from 'fs';
import { join as pathJoin } from 'path';

export { localHelper };
export { readFile as read } from './io.js';
export * from './all.js';

const LOCAL = 1;
export const EXPORTED = 2;
let state;
let count = 0;
const makeThing = () => ({});

function localHelper() {}

export function run() {}

setup(() => {
  const callbackLocal = () => {};
  function nestedHelper() {}
});

class LocalBox {
  static version = 1;
  #secret = 2;

  constructor(name) {
    this.name = name;
  }

  get value() {
    return this.#secret;
  }

  hide() {}
  #reset() {}
}

export class Service extends Base {
  start() {}
}
"#,
    r#"
- Module import private 'fs'
- Module import private 'path'
- Module item exported exports
- Module item exported './io.js'
- Module item exported './all.js'
- Constant item private LOCAL
- Constant item exported EXPORTED
- Variable item private state
- Variable item private count
- Function item private makeThing
- Function item private localHelper
- Function item exported run
- Class item private LocalBox
  - Field public version
  - Field private #secret
  - Constructor public constructor
  - Method public value
  - Method public hide
  - Method private #reset
- Class item exported Service
  - Method public start
"#,
  );
}

#[test]
fn extracts_javascript_signatures() {
  common::assert_outline_signature_snapshot(
    SupportLang::JavaScript,
    JAVASCRIPT_RULES,
    r#"
export class Service {
  constructor(name) {
    this.name = name;
  }

  start() {}
  #reset() {}
}
"#,
    r#"
- Class item exported Service | export class Service {
  - Constructor public constructor | constructor(name) {
  - Method public start | start() {}
  - Method private #reset | #reset() {}
"#,
  );
}

const WRAPPED: &str = r#"
(function () {
  'use strict';
  const LIMIT = 3;
  const helper = (x) => x + LIMIT;
  function run() {
    function inner() {}
    return helper(1);
  }
  class Box { open() {} }
  on('click', function () { function handler() {} });
  (function () { function deeper() {} })();
})();
(() => { function inArrow() {} })();
(async () => { async function inAsync() {} })();
!function (root) { function afterBang() {} }(this);
(function () { function withThis() {} }).call(this);
(function (w) { function calledInside() {} }(window));
(function (root, factory) { root.api = factory(); })(this, function () { function inModule() {} });
setup(() => { function callback() {} });
setup((function () { function argument() {} }));
const api = (function () { function inValue() {} return {}; })();
"#;

/// A file that is one call of a function has its definitions in that function; those of a callback,
/// or of a function inside a function, stay out.
#[test]
fn a_file_wrapped_in_a_function_has_its_definitions() {
  let expected = r#"
- Constant item private LIMIT
- Function item private helper
- Function item private run
- Class item private Box
  - Method public open
- Function item private inArrow
- Function item private inAsync
- Function item private afterBang
- Function item private withThis
- Function item private calledInside
- Function item private inModule
- Constant item private api
"#;
  common::assert_outline_snapshot(SupportLang::JavaScript, JAVASCRIPT_RULES, WRAPPED, expected);
}

/// An exported binding is a definition with or without its semicolon.
#[test]
fn exports_without_semicolons_are_definitions() {
  common::assert_outline_snapshot(
    SupportLang::JavaScript,
    JAVASCRIPT_RULES,
    "export const render = (state) => state\nexport let count = 0\nexport const done = true;\n",
    "\n- Constant item exported render\n- Variable item exported count\n- Constant item exported done\n",
  );
}
