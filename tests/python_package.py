"""Check an installed ansi-runtime client against a local release of ansi."""

import asyncio
from importlib.metadata import distribution
from pathlib import Path
import sys
import tempfile

import ansi
from ansi import Runtime


async def check_server(server):
    startup = []
    async for line in server.stderr:
        if line.startswith(b"9P listening on "):
            address = line.decode().split()[-1]
            async with Runtime.connect(address) as runtime:
                agents = await runtime.agents()
                assert "example" in {agent["slug"] for agent in agents}, agents
            print(f"Found example on {address} using {ansi.__file__}")
            return
        startup.append(line.decode())
    raise RuntimeError("ansi exited before opening its 9P listener\n" + "".join(startup))


async def main(cli, version):
    package = distribution("ansi-runtime")
    assert package.version == version, package.version
    assert Path(ansi.__file__).samefile(package.locate_file("ansi/__init__.py"))
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        (root / "home").mkdir()
        (root / "agents").mkdir()
        (root / "agents/example.md").write_text("---\nname: Example\n---\nSay hello.\n")
        server = await asyncio.create_subprocess_exec(
            Path(cli).resolve(), "runtime", "serve", "--listen", "127.0.0.1:0",
            cwd=root, stdout=asyncio.subprocess.DEVNULL, stderr=asyncio.subprocess.PIPE,
            # Listing agents needs neither provider credentials nor a VM.
            env={
                "HOME": str(root / "home"),
                "PATH": "/usr/bin:/bin",
                "ANSI_SHELL_CONTROLLER": "/bin/false",
            },
        )
        try:
            await asyncio.wait_for(check_server(server), timeout=15)
        finally:
            if server.returncode is None:
                server.terminate()
            await server.wait()


if __name__ == "__main__":
    asyncio.run(main(*sys.argv[1:]))
