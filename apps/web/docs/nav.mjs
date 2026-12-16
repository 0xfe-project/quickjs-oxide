function page(slug, title, file = 'apps/web/docs/' + slug + '.md') {
  return { slug, title, file };
}
export const DOC_NAV = [
  { title: 'Start', items: [page('install', 'Installation', 'docs/install.md'), page('cli', 'Interpreter'), page('compiler', 'Native compiler', 'docs/compiler.md')] },
  { title: 'Integrate', items: [page('embed', 'Rust and C', 'docs/embedding.md'), page('api', 'Rust API', 'docs/api.md'), page('values', 'Values and calls'), page('functions', 'Rust functions'), page('host', 'Host services'), page('modules', 'Modules'), page('jobs', 'Promises and jobs'), page('limits', 'Errors and limits'), page('webassembly', 'WebAssembly')] },
  { title: 'Internals', items: [page('architecture', 'Architecture', 'docs/architecture.md'), page('benchmarks', 'Benchmarks', 'docs/benchmarks.md')] },
];
