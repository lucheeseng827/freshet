# freshet-planner

The Freshet backfill planner as a Python module. Give it your models' SQL and it
answers which models a change must rebuild: the minimal, column-pruned set, in
build order, with the reason for each.

It runs in-process. There is no daemon to start and no Rust toolchain to install:
one `abi3` wheel covers CPython 3.8 and later.

```sh
pip install freshet-planner
```

```python
import freshet_planner

plan = freshet_planner.plan_dict({
    "sources": {"raw_orders": ["order_id", "customer_id", "amount", "order_day"]},
    "models": [
        {"name": "stg_orders", "sql": "select order_id, customer_id, amount, order_day from raw_orders",
         "materialization": "incremental"},
        {"name": "customer_ltv", "sql": "select customer_id, amount from stg_orders"},
        {"name": "daily_revenue", "sql": "select order_day, amount from stg_orders",
         "materialization": "incremental"},
    ],
})
for model in plan["models"]:
    print(model["name"], model["reason"], model["depends_on"])

# Keep plan["next_state"] and send it back as "prior_state" with the next change:
# only what that change reaches is rebuilt.
```

## The API

| Name | What it does |
| --- | --- |
| `plan(request_json: str) -> str` | The wire response, verbatim. Errors come back as its `error` field, exactly as the CLI, the C ABI and the WebAssembly build return them. |
| `plan_dict(request: dict) -> dict` | The same, parsed. A planner error raises `PlannerError` instead. |
| `PlannerError` | Has `.code`, `.message` and `.response`. |
| `WIRE_CONTRACT_VERSION` | The request and response contract this wheel speaks. |

The request and response are documented in
[docs/API.md](https://github.com/lucheeseng827/freshet/blob/main/docs/API.md).

## Wheels

Wheels are published for Linux (x86_64 and aarch64, manylinux2014), macOS (arm64
and x86_64) and Windows (x86_64). There is no source distribution: the module is
built from the Freshet workspace, which a single sdist cannot carry. On another
platform, build it from a checkout:

```sh
pip install maturin
cd crates/freshet-py && maturin build --release
```

Apache-2.0. Source: <https://github.com/lucheeseng827/freshet>.
