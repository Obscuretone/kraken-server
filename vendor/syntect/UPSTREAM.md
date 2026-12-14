# Syntect 5.3.0 in Kraken

This is the library source and bundled assets from the released Syntect 5.3.0 crate, built from [e467084](https://github.com/trishume/syntect/commit/e4670846ecf16d8832db6c43d531bec466214e27). The upstream license is in LICENSE.txt.

Cargo.toml and src/dumps.rs backport the serializer change from [Syntect PR #694](https://github.com/trishume/syntect/pull/694). The PR's unreleased parser cannot decode the current two-face grammar bundle. This backport keeps the 5.3.0 parser and grammar format. Remove the Cargo patch and vendor directory when a published Syntect and two-face pair loads the full grammar catalog with a maintained serializer.
