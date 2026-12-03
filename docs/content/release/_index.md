---
title: Releases
linkTitle: Releases
description: How codeweb is versioned and released.
weight: 200
---

## Releases {#releases}

codeweb versions live in `Cargo.toml` and are tagged on GitHub. The current application version is **0.9.11**. Release notes and tagged archives are published on the GitHub [releases page](https://github.com/c2j/codeweb/releases).

## Installing {#installing}

codeweb is distributed as source. Build the binary yourself with the feature set you need — see [Getting started]({{< relref "/docs/getting-started.md" >}}#build-from-source):

```bash
git clone https://github.com/c2j/codeweb.git
cd codeweb
cargo build --release --features full   # or a narrower feature set
```

`cargo build` reads `Cargo.lock`, so a fresh clone reproduces the exact dependency versions the release was tested with.

## Multi-platform builds {#multi-platform-builds}

A separate GitHub Actions workflow builds release artifacts for the supported platforms on every release tag. The artifacts appear on the release page alongside the notes.
