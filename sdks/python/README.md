# spawnbox (Python SDK)

Zero-dependency Python SDK for the self-hosted [Spawnbox](https://github.com/TulipFarm/spawnbox) microVM sandbox runtime.

## Usage

```python
import os
from spawnbox import SpawnboxClient

client = SpawnboxClient(
    os.environ.get("SPAWNBOX_URL", "http://127.0.0.1:8080"),
    os.environ.get("SPAWNBOX_API_KEY", ""),
)

with client.create_sandbox("python-3.12") as sb:
    res = sb.exec("python3 -c 'print(6 * 7)'")
    print(res["stdout"])
```
