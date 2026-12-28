OxStr
=====

[![actions status](https://github.com/oxigraph/oxstr/workflows/build/badge.svg)](https://github.com/oxigraph/oxstr/actions)
[![Latest Version](https://img.shields.io/crates/v/oxstr.svg)](https://crates.io/crates/oxstr)
[![Released API docs](https://docs.rs/oxstr/badge.svg)](https://docs.rs/oxstr)

A compact Rust string type that can hold either borrowed, inlined or reference-counted owned data.

`OxStr<'a>` is conceptually a fusion of `Arc<str>` and `Cow<'a, str>`:
it can store either a borrowed string slice (`&'a str`) without allocating or an
immutable-length, reference-counted string similar to `Arc<str>`. Cloning owned values is cheap.
It also stores strings of 15 bytes or fewer inline, without any pointer or allocation.

It is designed for use cases where a string is created once from a known input and then reused,
cloned, and shared extensively. The `OxString` type alias is available when a fully owned or
`'static` value is required.

Cloning an owned value increments its atomic reference count; cloning a borrowed or inlined value remains
borrowed or inlined and does not allocate.

```rust
use oxstr::OxStr;

let borrowed = OxStr::new("a longer borrowed string");
let owned = OxStr::new_owned("a longer borrowed string");

assert_eq!(borrowed.as_str(), "a longer borrowed string");
assert_eq!(owned.as_str(), "a longer borrowed string");
```

The `concat` method copies the supplied slices directly into inline storage or a single allocation.

```rust
use oxstr::OxStr;

assert_eq!(OxStr::concat(["foo", " ", "bar"]), "foo bar");
```

The `oxformat!` macro uses the same syntax as `format!` and returns an `OxString`:

```rust
use oxstr::{OxString, oxformat};

let name = "world";
let message: OxString = oxformat!("Hello, {name}!");
assert_eq!(message, "Hello, world!");
```

Features:
- `serde`: to enable `serde` integration.
- `std`: to add some extra features relying on the `std` library
  (enabled by default, disable if you want no-std compatibility).


## License

This project is licensed under either of

* Apache License, Version 2.0, ([LICENSE-APACHE](LICENSE-APACHE) or
  `<http://www.apache.org/licenses/LICENSE-2.0>`)
* MIT license ([LICENSE-MIT](LICENSE-MIT) or
  `<http://opensource.org/licenses/MIT>`)

at your option.

### Contribution

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in oxstr by
you, as defined in the Apache-2.0 license, shall be dual licensed as above, without any additional terms or conditions.
