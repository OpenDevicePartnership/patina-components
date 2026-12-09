# Patina Random

`patina_random` provides the Patina random-number service and a UEFI RNG protocol adapter.

- [`RngProducer`](https://docs.rs/patina_random/latest/patina_random/struct.RngProducer.html)
  configures RNG sources and provides the service. See its documentation for configuration options and examples.
- [`RngProtocolPublisher`](https://docs.rs/patina_random/latest/patina_random/struct.RngProtocolPublisher.html)
  exposes the service through the UEFI RNG protocol.

The default configuration prefers CPU-backed sources and includes an **insecure timer fallback**,
which is not suitable for cryptographic use.

Custom u64 sources implement
[`RngSourceU64`](https://docs.rs/patina_random/latest/patina_random/source/trait.RngSourceU64.html).

## License

Copyright (c) Microsoft Corporation.

SPDX-License-Identifier: Apache-2.0
