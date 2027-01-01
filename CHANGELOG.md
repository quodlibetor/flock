# Changelog

## [0.0.12](https://github.com/quodlibetor/flock/compare/v0.0.11...v0.0.12) - 2027-01-01

### 🐛 Bug Fixes

- **(backfill)** a read of /proc/locks that leaves out a holder no longer stops backfilling by Brandon W Maister in [68fa23f](https://github.com/quodlibetor/flock/commit/68fa23f030c27e8793ef4c198664ef8f96396a2d)

### ⚡ Performance

- **(status)** --status uses a quarter to a hundredth of the CPU by Brandon W Maister in [fa19e42](https://github.com/quodlibetor/flock/commit/fa19e42bf8e6f817da7415fd56282a1b920487ab)

## [0.0.11](https://github.com/quodlibetor/flock/compare/v0.0.10...v0.0.11) - 2027-01-01

### 🚀 Features

- --event-log appends a JSON line as a lock is asked for, taken, refused and released by [@quodlibetor](https://github.com/quodlibetor) in [134513d](https://github.com/quodlibetor/flock/commit/134513d1263d99ae964d1cbc4cf9564cf65a1f08)

## [0.0.10](https://github.com/quodlibetor/flock/compare/v0.0.9...v0.0.10) - 2026-12-29

### 🚀 Features

- warn when a run kept waiting for CPUs, and judge descriptor-mode holders by [@quodlibetor](https://github.com/quodlibetor) in [ec2135d](https://github.com/quodlibetor/flock/commit/ec2135d74722187432f76d449bba081f19ab6c73)

## [0.0.9](https://github.com/quodlibetor/flock/compare/v0.0.8...v0.0.9) - 2026-12-29

### 🚀 Features

- warn when a --cpus run needed far fewer CPUs than it held by [@quodlibetor](https://github.com/quodlibetor) in [f13e1b1](https://github.com/quodlibetor/flock/commit/f13e1b171e8e059b264fc66974d717051a2e6a0e)
- small requests run ahead of a large one they cannot delay by [@quodlibetor](https://github.com/quodlibetor) in [8ab62cf](https://github.com/quodlibetor/flock/commit/8ab62cf87e84e20e6fab2e49a3bacdba16425543)

### 🐛 Bug Fixes

- --status measures a holder's CPU use correctly by [@quodlibetor](https://github.com/quodlibetor) in [acf093c](https://github.com/quodlibetor/flock/commit/acf093c45dffdbf002d74e7101824d1a3a9afc22)

## [0.0.8](https://github.com/quodlibetor/flock/compare/v0.0.7...v0.0.8) - 2026-12-19

### 🚀 Features

- --cores gives a weighted reader whole physical cores by [@quodlibetor](https://github.com/quodlibetor) in [605f631](https://github.com/quodlibetor/flock/commit/605f6318bc5ae2556ccaac510005444ef1cc8d42)

## [0.0.7](https://github.com/quodlibetor/flock/compare/v0.0.6...v0.0.7) - 2026-12-13

### 🚀 Features

- --status names a pool's holders and waiters, and flags a holder stalled while holding tokens by [@quodlibetor](https://github.com/quodlibetor) in [685e2a7](https://github.com/quodlibetor/flock/commit/685e2a7c4bb76e0e5a0f7d8d125a3e4aaba2ff7d)

## [0.0.6](https://github.com/quodlibetor/flock/compare/v0.0.5...v0.0.6) - 2026-12-10

### 🚀 Features

- --cpus confines a weighted holder to the CPUs of its slots by [@quodlibetor](https://github.com/quodlibetor) in [48b55ef](https://github.com/quodlibetor/flock/commit/48b55ef65c8f482ba3332fbff0b995ae7c6ebdef)

## [0.0.5](https://github.com/quodlibetor/flock/compare/v0.0.4...v0.0.5) - 2026-11-13

### 🐛 Bug Fixes

- **(ci)** find coverage binaries in Rust 1.100's new build-dir layout by [@quodlibetor](https://github.com/quodlibetor) in [bc7aa4b](https://github.com/quodlibetor/flock/commit/bc7aa4b5ec6e6684bfdc6f4f3a22ca13838eefd2)
- **(mise)** install cargo-dist without the exe option the github backend rejects by [@quodlibetor](https://github.com/quodlibetor) in [52c2668](https://github.com/quodlibetor/flock/commit/52c2668578b8294d19af81847a7beaf2f47f129e)
- **(pool)** a short allocator re-sweeps the whole pool instead of parking on one slot by [@quodlibetor](https://github.com/quodlibetor) in [47ece08](https://github.com/quodlibetor/flock/commit/47ece085592316436850a4ed9798052c28839ceb)
- **(release)** Upgrade dist to 0.34.0 to move off retired macos-14 runner by [@quodlibetor](https://github.com/quodlibetor) in [fe4cffa](https://github.com/quodlibetor/flock/commit/fe4cffa020d273b97931c1a55478aa65cbdd0145)

### 📚 Documentation

- weighted mode's interop with plain exclusive holders is exclusion, not fairness by [@quodlibetor](https://github.com/quodlibetor) in [3ac7d13](https://github.com/quodlibetor/flock/commit/3ac7d136fcabba9742a8b14de1263d0f15cc4024)

### ⚙️ Miscellaneous Tasks

- Remove package.homepage from Cargo.toml by [@quodlibetor](https://github.com/quodlibetor) in [#9](https://github.com/quodlibetor/flock/pull/9)

## [0.0.4](https://github.com/quodlibetor/flock/compare/v0.0.3...v0.0.4) - 2026-08-01

### 🧪 Testing

- make the suite pass on Linux, and add a way to run it there by [@quodlibetor](https://github.com/quodlibetor) in [421d276](https://github.com/quodlibetor/flock/commit/421d2768e752a205797e32639962cd63fa66c2c5)

## [0.0.3](https://github.com/quodlibetor/flock/compare/v0.0.2...v0.0.3) - 2026-08-01

### 🚀 Features

- weighted token pool (--tokens K --pool N) with writer preference and legacy interop by [@quodlibetor](https://github.com/quodlibetor) in [86b879c](https://github.com/quodlibetor/flock/commit/86b879cc1311a03ce225fd07d591bd850c161c2c)
- descriptor-mode parity for the weighted token pool by [@quodlibetor](https://github.com/quodlibetor) in [25baaa6](https://github.com/quodlibetor/flock/commit/25baaa6329620d5feb33d77f1787102a992a7d73)

## [0.0.2](https://github.com/quodlibetor/flock/compare/v0.0.1...v0.0.2) - 2026-07-15

### 🚀 Features

- descriptor mode: lock an inherited fd (flock <fd>) by [@quodlibetor](https://github.com/quodlibetor) in [bf7b697](https://github.com/quodlibetor/flock/commit/bf7b6971460cb43ff576d1e5c53160c54e95421a)

## [0.0.1] - 2026-07-15

### 🚀 Features

- flock CLI holding an atomic, OS-managed, death-safe file lock by [@quodlibetor](https://github.com/quodlibetor) in [18f09e9](https://github.com/quodlibetor/flock/commit/18f09e98b6df7644a36c1d652dc4afb3a0d9f532)

### 🧪 Testing

- prove mutual exclusion under contention and SIGKILL death-release by [@quodlibetor](https://github.com/quodlibetor) in [7bf8944](https://github.com/quodlibetor/flock/commit/7bf89441abbf3a8230a8f3e49d6242a9e43b2a77)

### ⚙️ Miscellaneous Tasks

- build, release, and CI setup by [@quodlibetor](https://github.com/quodlibetor) in [#1](https://github.com/quodlibetor/flock/pull/1)

<!-- generated by git-cliff -->
