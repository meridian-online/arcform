# Run by `op: uv@1`: reads the input and writes it back with the interpreter's version.
import pathlib
import sys

text = pathlib.Path(sys.argv[1]).read_text().strip()
out = pathlib.Path(sys.argv[2])
out.parent.mkdir(parents=True, exist_ok=True)
out.write_text(f"{text} on python {sys.version_info.major}.{sys.version_info.minor}\n")
print(f"tools - uv ran the script: {out.read_text().strip()}")
