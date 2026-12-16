# Tachyon distribution

The release workflow responds to version tags. It packages the tachyon interpreter, WebAssembly bindings and Rust crates. The tachyonc compiler currently needs a source checkout, headers and the matching static ABI library. Do not distribute the driver alone.

Verify registry name ownership, version availability, repository permissions and artifact checksums before tagging. The site workflow is separate. It publishes static assets with the tachyon Worker on https://tachyon.0xfe.tech/ on main or manual dispatch. Confirm that the configured account manages 0xfe.tech and that CLOUDFLARE_API_TOKEN can deploy Workers and attach the custom domain. A push to the tachyon branch does not publish the site.
