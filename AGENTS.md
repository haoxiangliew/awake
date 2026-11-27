direnv already loads the Nix dev shell, and `flake.nix` provides all tools. Don't run `cargo install` or `rustup`.

Keep `awake` a single small crate. Code lives in domain modules: `awake` runs the session, `power` reads the battery, `sleep` blocks sleep, and `system` holds what both need from the OS. Only `main.rs` and `cli.rs` sit at the top of `src/`. Add a dependency only when it replaces real code, and prefer crates without default features.

Errors are typed with `thiserror`. Each module that can fail has its own error enum, and `Error` in `src/awake/error.rs` wraps them with context. Don't add `anyhow` outside tests.

Fix the code instead of suppressing lints. Use `#[expect(lint, reason = "...")]` only when a lint is wrong for that item.

Borrow instead of cloning.

Tests that need fallible setup should return `anyhow::Result<()>` and use `?`.

Whatever path `awake` exits by, it must re-enable sleep if it disabled it. Never leave `pmset disablesleep 1` behind.
