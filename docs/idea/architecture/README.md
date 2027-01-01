# Design ideas

Places where the code could have a cleaner shape, found while fixing TODOs on 2027-01-01 and 2027-01-02.

An idea is not a decision and not a task. Nobody has agreed to it, and its size and risk are estimates. To act on one, check it against the code again, then add a TODO with `/todo-add` or open a refactor PR, and delete the idea here in the same change. Decided designs are in [`docs/architecture/`](../../architecture/README.md), and tasks are in [`docs/todos/`](../../todos/README.md).

| File | Holds |
| --- | --- |
| [browser-sdk.md](browser-sdk.md) | `sdk/js`: catalog, player, CMAF review, `MoqSession`, the wasm boundary |
| [moqt-and-sdks.md](moqt-and-sdks.md) | `crates/moqt`, `crates/broadcast` and what the Python and browser SDKs build on them |
| [relay.md](relay.md) | `services/relay`: directory, cache, egress |
| [services.md](services.md) | The recorder, bot-dispatcher, console, and the live-translate example |
| [ci.md](ci.md) | Workflows and the repository rule checker |

Each idea has four parts:

- **Now**: what the code does, by file and symbol.
- **Cost**: the bug or the reading effort it causes.
- **Cleaner**: the shape that would remove the cost.
- **Size and risk**: a rough estimate. What was not checked is marked *unverified*.
