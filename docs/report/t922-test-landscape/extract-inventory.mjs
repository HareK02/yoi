// T-922 commit-fixed static observation, not a test runner or a measurement service.
// From checkout root: node docs/report/t922-test-landscape/extract-inventory.mjs <cargo-metadata.json> <output-directory>
import fs from 'node:fs';
import path from 'node:path';
import { execFileSync } from 'node:child_process';
const [metadataFile, output] = process.argv.slice(2);
if (!metadataFile || !output) throw new Error('metadata JSON and output directory required');
const root = process.cwd();
const metadata = JSON.parse(fs.readFileSync(metadataFile, 'utf8'));
const files = execFileSync('git', ['ls-files', '-z'], { encoding: 'utf8' }).split('\0').filter(Boolean).sort();
const read = (f) => fs.readFileSync(f, 'utf8');
const relative = (f) => path.relative(root, f).replaceAll('\\', '/');
const packages = metadata.packages.toSorted((a, b) => a.name.localeCompare(b.name));
const owner = (f) => packages.find(p => f.startsWith(relative(path.dirname(p.manifest_path)) + '/'))?.name ?? '-';
fs.mkdirSync(output, { recursive: true });
function tsv(name, header, rows) {
  fs.writeFileSync(path.join(output, name), [header, ...rows].map(r => r.map(x => String(x).replaceAll('\t', ' ').replaceAll('\n', ' ')).join('\t')).join('\n') + '\n');
}
const targets = packages.flatMap(p => p.targets.map(t => [p.name, t.name, t.kind.join(','), relative(t.src_path), t.test, t.doctest, t['required-features']?.join(',') || '-', metadata.workspace_default_members.includes(p.id)]));
tsv('rust-targets.tsv', ['package', 'target', 'kind', 'source', 'test_flag', 'doctest_flag', 'required_features', 'default_member'], targets);
const declarations = [], rustFiles = [], fences = [], macros = [], buildSites = [];
for (const f of files.filter(f => /^(crates|tests)\/.*\.rs$/.test(f))) {
  const lines = read(f).split('\n');
  let count = 0;
  for (let i = 0; i < lines.length; i++) {
    if (/^\s*#\[(test\]|tokio::test\b|async_std::test\b)/.test(lines[i])) {
      const tail = lines.slice(i + 1, i + 25).join('\n');
      const name = /\bfn\s+([\w$]+)/.exec(tail)?.[1] ?? '?';
      declarations.push([owner(f), f, i + 1, lines[i].trim(), name]);
      count++;
    }
    if (/macro_rules!/.test(lines[i])) macros.push([owner(f), f, i + 1, lines[i].trim()]);
    if (/^\s*\/\/[/!]\s*```/.test(lines[i]) && /```\S/.test(lines[i])) fences.push([owner(f), f, i + 1, lines[i].trim(), 'rustdoc-comment-tag; closing/untyped not counted']);
    if (/Command::new\(|trybuild::|\.compile_fail\(|\.pass\(|include_(?:str|bytes)!/.test(lines[i])) buildSites.push([owner(f), f, i + 1, lines[i].trim().slice(0, 240)]);
  }
  rustFiles.push([owner(f), f, count, lines.length]);
}
tsv('rust-declarations.tsv', ['package_by_path', 'file', 'attribute_line', 'attribute', 'lexical_fn_not_expanded_case'], declarations);
tsv('rust-files.tsv', ['package_by_path', 'file', 'lexical_test_attributes', 'lines_including_final_empty'], rustFiles);
tsv('rust-macros.tsv', ['package_by_path', 'file', 'line', 'declaration_not_expansion'], macros);
for (const f of files.filter(f => /^crates\/.*\.md$/.test(f))) {
  const lines = read(f).split('\n');
  let inside = false;
  lines.forEach((line, i) => {
    if (/^```/.test(line)) {
      if (!inside) fences.push([owner(f), f, i + 1, line, 'markdown-fence; rustdoc inclusion/language unresolved']);
      inside = !inside;
    }
  });
}
tsv('doc-fences.tsv', ['package_by_path', 'file', 'line', 'fence', 'meaning'], fences);
tsv('build-sites.tsv', ['package_by_path', 'file', 'line', 'candidate_source'], buildSites);
const memberManifests = new Set(packages.map(p => relative(p.manifest_path)));
tsv('auxiliary-manifests.tsv', ['file', 'membership'], files.filter(f => f.endsWith('Cargo.toml') && f !== 'Cargo.toml' && !memberManifests.has(f)).map(f => [f, 'outside root workspace; internal-build/template candidate, not extra normal suite']));
const webTasks = [], jsFiles = [], jsSites = [];
for (const base of ['.', 'web/workspace', 'tools/web-ux']) {
  const config = base === '.' ? 'deno.json' : base + '/deno.json';
  for (const [task, command] of Object.entries(JSON.parse(read(config)).tasks)) {
    webTasks.push([config, task, command]);
  }
}
tsv('entrypoints.tsv', ['config', 'task', 'command'], webTasks);
for (const f of files.filter(f => /^(web\/workspace|tools|crates|tests|resources)\/.*\.[cm]?[jt]sx?$/.test(f))) {
  const lines = read(f).split('\n');
  const sites = [];
  lines.forEach((line, i) => {
    if (/\bDeno\.test\s*\(|\b(?:it|test)(?:\.(?:each|skip|todo|only))?\s*\(/.test(line)) sites.push([f, i + 1, line.trim().slice(0, 240)]);
  });
  const taskRefs = webTasks.filter(([config, , command]) => command.includes(path.posix.relative(path.posix.dirname(config), f)));
  const component = /^web\/workspace\/src\/.*\.browser\.spec\.ts$/.test(f);
  const uxUnit = /^tools\/web-ux\/tests\/.*(?:_test|\.test)\.[jt]s$/.test(f);
  if (sites.length || component || uxUnit || /(?:tests?|spec)[/.]/.test(f) || /(?:_test|\.test|\.spec)\.[jt]s$/.test(f)) {
    jsFiles.push([f, sites.length, component ? 'vitest-glob' : uxUnit ? 'ux-directory' : taskRefs.length ? 'task-literal-reference' : 'no-direct-task-reference', taskRefs.map(([config, task]) => config + ':' + task).join(',') || '-']);
    jsSites.push(...sites);
  }
}
tsv('js-files.tsv', ['file', 'lexical_registration_sites', 'static_selection_hint_not_execution', 'literal_task_refs_including_indirect_scripts'], jsFiles);
tsv('js-registration-sites.tsv', ['file', 'line', 'lexical_registration_not_expanded_case'], jsSites);
const summary = {
  source: execFileSync('git', ['rev-parse', 'HEAD'], { encoding: 'utf8' }).trim(),
  tree: execFileSync('git', ['rev-parse', 'HEAD^{tree}'], { encoding: 'utf8' }).trim(),
  method: 'tracked files + offline Cargo metadata --no-deps; regex lexical only, no cfg/module/macro resolution, no test binary listing',
  packages: packages.length, defaultMembers: metadata.workspace_default_members.length,
  targets: targets.length, targetKinds: Object.fromEntries([...new Set(targets.map(t => t[2]))].map(k => [k, targets.filter(t => t[2] === k).length])),
  rustLexicalAttributes: declarations.length, rustFiles: rustFiles.length, rustMacroDefinitions: macros.length,
  docFenceCandidates: fences.length, jsFiles: jsFiles.length, jsRegistrationSites: jsSites.length,
  packageSizes: packages.map(p => ({ package: p.name, targets: targets.filter(t => t[0] === p.name).length, lexicalAttributes: declarations.filter(t => t[0] === p.name).length })),
};
fs.writeFileSync(path.join(output, 'summary.json'), JSON.stringify(summary, null, 2) + '\n');
console.log(JSON.stringify({ ...summary, packageSizes: undefined }, null, 2));
