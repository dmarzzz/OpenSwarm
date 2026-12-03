# ATIF schema provenance

`atif-v1.8.json` is generated from `Trajectory.model_json_schema()` in
[Harbor commit 4778ceba98314a3b0fe119249f7ac84fc0af08b7](https://github.com/harbor-framework/harbor/tree/4778ceba98314a3b0fe119249f7ac84fc0af08b7/src/harbor/models/trajectories),
package metadata `harbor==0.24.0`, using Python 3.12.13 and Pydantic 2.14.1.
Harbor's Apache-2.0 license is retained as `LICENSE.Harbor`. No Harbor executable
code or runtime dependency is bundled. The source model's default is ATIF-v1.8;
its schema also describes earlier version literals. OpenSwarm's projection
validator requires v1.8 and a deliberately narrower text-only subset.

Reproduce from that checkout in an isolated Python environment containing
Pydantic 2.14.1 and Harbor installed with `--no-deps`:

```python
import json
from pathlib import Path
from harbor.models.trajectories.trajectory import Trajectory
Path("src/openswarm/compat/schema/atif-v1.8.json").write_text(
    json.dumps(Trajectory.model_json_schema(), indent=2, sort_keys=True) + "\n"
)
```

JSON Schema cannot express every Pydantic validator. For example, Harbor checks
contiguous step IDs, same-step tool references, agent-only fields, ISO timestamps,
multimodal content, and subagent identifiers in Python validators. OpenSwarm
rejects unsupported fields and verifies contiguous IDs in its own projection;
its test also validates actual exported data through the original Harbor model.
It does not claim to validate arbitrary ATIF documents.
