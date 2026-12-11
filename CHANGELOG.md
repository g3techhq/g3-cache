# Changelog

All notable changes to `g3-cache` are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project
adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Fixed

- A cold start no longer throws away what the screens restored from the
  store. The first `set_cache_owner` of a run, for the owner the store was
  written for, used to start a new generation: every read restoring at the
  time was discarded and started again once the store had been checked, which
  held the first screen back by most of its paint. It now keeps them; another
  owner still empties the cache as before.

## [0.3.0] - not yet released

Published together with Dioxus 0.8.0; the date is set then.

### Changed (breaking)

- Version 0.3: depend on `g3-cache = "0.3"`. A `"0.2"` requirement no longer
  matches `main`, so Cargo quietly takes 0.2.1 (Dioxus 0.7) from crates.io
  instead of the `[patch.crates-io]` entry.
- Cached values must be `Send + Sync`, and Dioxus 0.8 is required (both
  below).

### Changed

- Build against Dioxus `=0.8.0-alpha.3` from the Gateway3B fork (upstream
  `main` plus g3 commits), taken through `[patch.crates-io]`. Apps must use
  the same fork; the 0.2 releases stay on Dioxus 0.7.9.
- Keep the client cache once per process rather than per thread. On Android,
  Dioxus runs event handlers on WebView worker threads, where `Cached::peek`
  answered `None` for a screen showing data, and `update_cached` and
  invalidations missed what screens read. Cached values must now be
  `Send + Sync`.
- A memo or effect over `Cached::read` that ran in the gap after an owner
  change no longer stays at `None`: `read` now subscribes to the hook's
  generation, so it reruns once the new owner's answer is in. A Tawny feed
  page showed an empty grid over a full page until it was refreshed.
- Mobile and desktop write the persistent store on a thread of their own.
  Writes ran on the thread that awaited them, which on Android renders the
  app and answers the WebView, and each save read and parsed every stored
  answer to decide what to evict. With a few hundred answers, opening a
  screen in a Tawny debug build froze a navigation for seconds. A save now
  evicts only when the store is over its limits, and reads just the stamp
  of each answer when it does. A `max_entries` or `max_bytes` below ten no
  longer empties the store each time it fills.
- `set_cache_owner` with the owner the cache already settled on does
  nothing. It used to start over each time, emptying memory, so every mounted
  screen flashed empty when a session check reran.
- The web store evicts only when it is over its limits, as the native store
  does. Every save scanned and parsed every IndexedDB entry on the browser's
  main thread; now a save asks IndexedDB for the entry count, and stored bytes
  are measured once per session and tracked between scans.

## [0.2.1] - 2026-10-11

- Reject staged local shared-library dependencies in the commit hook.
- Bound client memory and persistent storage with configurable `max_entries` (256) and `max_bytes` (32 MiB payload estimate); evict old entries and remove expired disk answers.
- Reject late restores and fetches from previous cache owners and immediately hide their mounted answers.

## [0.2.0] - 2026-09-26

### Added

- `update_cached`, `update_all_cached` and `update_cached_key`: edit what
  mounted screens show before a mutation's round trip, reconciled by the
  invalidation that follows it.
- `Cached::pending`: whether a fetch is in flight, for pull-to-refresh.
- `Cached::peek`: the value without subscribing, for event handlers.
- A `desktop` feature: the redb store, in the user's cache directory.

### Fixed

- IndexedDB requests run on a task of their own. A cached read rerunning
  mid-request dropped the handler IndexedDB still calls, which threw
  "closure invoked recursively or after being dropped".

## [0.1.0] - 2026-09-25

### Added

Briefly published as part of the since-yanked `g3-kit`:

- Client cache: `use_cached` (a server function and its arguments) and
  `use_cached_key` (a named key), answered from memory, then a persistent
  store (IndexedDB on web, redb on mobile), then the server.
- `invalidate_cached`, `invalidate_cached_call`, `invalidate_cached_key`,
  `invalidate_cached_name` and `invalidate_all_cached`; refetching on app
  focus; `set_cache_owner`, which empties the cache when the signed-in user
  changes and gates persistence until called.
- `#[cache_shared(cdn = .., server = ..)]` for server functions whose answer
  is the same for every visitor, refusing non-`GET` routes, session-like
  extractors and `FullstackContext` reads at compile time.
- `ServerCache`, a `const`-constructible in-process cache for `static`s, and
  a `moka` re-export.
- `cdn::cdn_cache_for` and `cdn_cache_guard`: standard `Cache-Control`
  headers for any CDN, with session cookies stripped from shared responses
  and `private, no-cache` on every other API response.
