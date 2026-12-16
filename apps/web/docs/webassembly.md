# WebAssembly

## Build the site

Use Node 20.11 or newer and the compiler version pinned by the workspace.

~~~sh
rustup target add wasm32-unknown-unknown
cargo install wasm-bindgen-cli --locked --version 0.2.126
npm ci --ignore-scripts
./scripts/web/build-site.sh
python3 -m http.server 8080 --directory target/pages
~~~

Open http://localhost:8080/ over HTTP. The worker loads the generated glue and module, evaluates the fractal source once, then calls the script for each band. The page paints the pixels. The Source tab displays the exact files used.

## Sessions

The evaluate export creates an isolated environment. Use a Session to keep definitions between calls. Its eval method returns ok, kind and text fields. Call free when the session ends. File helpers from the native command line are not installed.

## Verify

Run scripts/web/test-site.sh for the Node and WebAssembly checks. Install Playwright Chromium and run npm run test:browser for rendering, navigation and link checks.
