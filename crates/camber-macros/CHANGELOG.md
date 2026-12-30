# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.12.0](https://github.com/jostled-org/camber/compare/camber-macros-v0.11.1...camber-macros-v0.12.0) - 2026-12-30

### Other

- *(deps)* [**breaking**] update lockfile, jemallocator 0.8 and mimalloc 3.7

## [0.11.1](https://github.com/jostled-org/camber/compare/camber-macros-v0.11.0...camber-macros-v0.11.1) - 2026-12-29

### Fixed

- *(packaging)* include both licenses in every Camber crate

### Other

- pin pedant 0.31.1 and fix its new findings

## [0.11.0](https://github.com/jostled-org/camber/compare/camber-macros-v0.10.3...camber-macros-v0.11.0) - 2026-10-30

### Added

- [**breaking**] add turns, policy inspection, and cross-origin redirects

## [0.10.3](https://github.com/jostled-org/camber/compare/camber-macros-v0.10.2...camber-macros-v0.10.3) - 2026-10-23

### Added

- *(http)* let stream handlers start an SSE feed

## [0.10.2](https://github.com/jostled-org/camber/compare/camber-macros-v0.10.1...camber-macros-v0.10.2) - 2026-10-22

### Added

- *(http)* add async SSE registration for GET and POST

## [0.10.1](https://github.com/jostled-org/camber/compare/camber-macros-v0.10.0...camber-macros-v0.10.1) - 2026-10-22

### Added

- *(http)* let servers move or disable the resource health route

## [0.10.0](https://github.com/jostled-org/camber/compare/camber-macros-v0.9.0...camber-macros-v0.10.0) - 2026-10-13

### Added

- [**breaking**] implement bounded-outbound-http-streaming

### Other

- fix public http examples and compile-check them

## [0.9.0](https://github.com/jostled-org/camber/compare/camber-macros-v0.8.0...camber-macros-v0.9.0) - 2026-10-11

### Added

- [**breaking**] implement outbound-http-requests

## [0.8.0](https://github.com/jostled-org/camber/compare/camber-macros-v0.7.0...camber-macros-v0.8.0) - 2026-10-09

### Added

- [**breaking**] implement async-first-websockets

### Other

- *(macros)* [**breaking**] remove dependency alias support

### Breaking changes

- `#[camber::test]` requires the runtime dependency name `camber`. Dependency aliases are no longer supported.

### Fixed

- Macro tests use the workspace dependency graph, without separate Cargo projects or ignored fixture lockfiles.

## [0.7.0](https://github.com/jostled-org/camber/compare/camber-macros-v0.6.1...camber-macros-v0.7.0) - 2026-10-06

### Added

- [**breaking**] harden integration contracts and add acknowledged nats publishing

## [0.6.1](https://github.com/jostled-org/camber/compare/camber-macros-v0.6.0...camber-macros-v0.6.1) - 2026-09-26

### Fixed

- stabilize compatibility checks and streaming failure tests

### Other

- *(release)* constrain semver checks to supported features

## [0.6.0](https://github.com/jostled-org/camber/compare/camber-macros-v0.5.0...camber-macros-v0.6.0) - 2026-08-21

### Added

- *(runtime)* [**breaking**] share one deadline across shutdown owners
- implement shared-immutable-websocket-payloads

## [0.5.0](https://github.com/jostled-org/camber/compare/camber-macros-v0.4.0...camber-macros-v0.5.0) - 2026-08-15

### Added

- [**breaking**] implement independent-websocket-directions

## [0.4.0](https://github.com/jostled-org/camber/compare/camber-macros-v0.3.1...camber-macros-v0.4.0) - 2026-08-14

### Added

- [**breaking**] implement bounded-streaming-multipart

## [0.3.1](https://github.com/jostled-org/camber/compare/camber-macros-v0.3.0...camber-macros-v0.3.1) - 2026-08-11

### Other

- *(macros)* remove descendant cleanup pid race

## [0.3.0](https://github.com/jostled-org/camber/compare/camber-macros-v0.2.3...camber-macros-v0.3.0) - 2026-08-08

### Added

- [**breaking**] implement structured-framework-rejections

## [0.2.3](https://github.com/jostled-org/camber/compare/camber-macros-v0.2.2...camber-macros-v0.2.3) - 2026-08-02

### Fixed

- *(release)* decouple workspace package versions

### Other

- *(deps)* update rust dependency graph

## [0.2.1](https://github.com/jostled-org/camber/compare/camber-macros-v0.2.0...camber-macros-v0.2.1) - 2026-07-23

### Fixed

- *(test)* stop codegen process-tree reaping from aborting on Linux

### Other

- stop test busy-waits from starving the runner

## [0.2.0](https://github.com/jostled-org/camber/compare/camber-macros-v0.1.8...camber-macros-v0.2.0) - 2026-07-22

### Other

- Synchronize the workspace release at version 0.2.0.

## [0.1.2](https://github.com/jostled-org/camber/compare/camber-macros-v0.1.1...camber-macros-v0.1.2) - 2026-04-07

### Other

- release v0.1.2
