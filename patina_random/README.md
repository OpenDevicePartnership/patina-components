# Patina Random

`patina_random` provides implementations for random number generation services and protocols through it's provided
Patina components.

See the [changelog](CHANGELOG.md) for release notes.

## Overview

- [`RngProducer`](https://docs.rs/patina_random/latest/patina_random/struct.RngProducer.html)
  configures RNG sources and provides the service. See its documentation for configuration options and examples.
- [`RngProtocolPublisher`](https://docs.rs/patina_random/latest/patina_random/struct.RngProtocolPublisher.html)
  exposes the service through the UEFI RNG protocol.

The default configuration prefers CPU-backed sources and includes an **insecure timer fallback**,
which is not suitable for cryptographic use.

Custom u64 sources implement
[`RngSourceU64`](https://docs.rs/patina_random/latest/patina_random/source/trait.RngSourceU64.html).

## Platform Integration

### Build Integration

Add the crate to the platform crate's dependencies:

```toml
[dependencies]
patina_random = "0.1"
```

### Configuration

RNG sources are selected when constructing `RngProducer`. Sources are used in registration order, and the first
source is the default generator. Register a secure source first whenever one is available.

- `RngProducer::new_default()` (or `RngProducer::default()`) registers the CPU-backed source when present, followed by
  the insecure timer fallback.
- `RngProducer::new_empty()` starts without sources. Add sources with `with_u64_source` for
  `RngSourceU64` implementations, or `with_raw_source` for `RngAlgorithmImpl` implementations.

```rust,no_run
use patina_random::{RngProducer, source};

// Default selection: CPU-backed source first, with the insecure timer fallback.
let default = RngProducer::new_default();

// CPU-backed source only, with no insecure fallback.
#[cfg(target_arch = "x86_64")]
let cpu_only = RngProducer::new_empty().with_u64_source(source::rdrand::RdRand::new().expect("RDRAND unavailable"));
#[cfg(target_arch = "aarch64")]
let cpu_only = RngProducer::new_empty().with_u64_source(source::rndr::Rndr::new().expect("RNDR unavailable"));
```

### Component Initialization

Add both components to the platform's `ComponentInfo::components()` implementation. `RngProducer` provides the
`Random` service; `RngProtocolPublisher` consumes it and installs `EFI_RNG_PROTOCOL`. Omit `RngProtocolPublisher`
if the platform only needs the Rust service.

```rust,ignore
use patina_dxe_core::{Add, Component, ComponentInfo};
use patina_random::{RngProducer, RngProtocolPublisher};

struct YourPlatform;

impl ComponentInfo for YourPlatform {
    fn components(mut add: Add<Component>) {
        add.component(RngProducer::new_default());
        add.component(RngProtocolPublisher);
    }
}
```

## License

Copyright (c) Microsoft Corporation.

SPDX-License-Identifier: Apache-2.0
