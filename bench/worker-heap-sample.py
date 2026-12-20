import errno
import os
from pathlib import Path
import sys
import time

pid = sys.argv[1]
sequence = int(sys.argv[2])
directory = Path("/run/krab-churn-heap")
status_path = Path("/proc") / pid / "status"

start = time.monotonic_ns()
status = status_path.read_text()
end = time.monotonic_ns()
print((start + end) // 2, flush=True)
print(*(line for line in status.splitlines() if line.startswith(("VmRSS:", "VmHWM:"))),
      sep="\n", flush=True)

if sequence == 0:
    sys.exit(0)

profile = directory / f"{sequence:03}.heap"
deadline = time.monotonic() + 15
if profile.exists():
    sys.exit(f"Duplicate heap profile request: {profile}")
while True:
    try:
        fd = os.open(directory / "request", os.O_WRONLY | os.O_NONBLOCK)
    except OSError as error:
        if error.errno not in (errno.ENOENT, errno.ENXIO) or time.monotonic() >= deadline:
            raise
        time.sleep(0.01)
    else:
        with os.fdopen(fd, "wb", buffering=0) as writer:
            writer.write(b"+")
        break

while not profile.is_file():
    if time.monotonic() >= deadline:
        sys.exit(f"Timed out waiting for {profile}")
    time.sleep(0.01)

with profile.open() as dump:
    if dump.readline().split()[:1] != ["heap_v2/65536"]:
        sys.exit(f"Invalid jemalloc profile header: {profile}")
print(f"heap-dump sequence={sequence} elapsed_ns={time.monotonic_ns() - end}")
