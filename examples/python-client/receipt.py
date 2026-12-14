"""Submit once, retry a lost reply, or collect an exact turn in another process."""
import argparse
import asyncio
import json
import os
from pathlib import Path
from uuid import uuid4

from ansi import Runtime


async def submit(runtime, job):
    session = await runtime.spawn(agent=job["agent"], session_id=job["session"])
    turn = await session.send(job["text"], key=job["key"])
    return {"session": session.id, "turn": turn.id}


async def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", choices=["submit", "retry", "follow-up", "collect"])
    action = parser.parse_args().action
    request = Path("request.json")
    receipt = Path("receipt.json")
    async with Runtime.connect(os.getenv("ANSI_ENDPOINT", "127.0.0.1:5640")) as runtime:
        if action == "submit":
            # Never overwrite the identity of an earlier request.
            with request.open("x") as file:
                json.dump({
                    "session": str(uuid4()), "key": str(uuid4()), "agent": "builds",
                    "text": "Build 41 failed. Build 42 passed. Which build passed?",
                }, file)
        if action in ("submit", "retry"):
            saved = await submit(runtime, json.loads(request.read_text()))
            data = json.dumps(saved)
            receipt.write_text(data + "\n")
            print(data)
            return

        saved = json.loads(receipt.read_text())
        session = await runtime.session(saved["session"])
        if action == "follow-up":
            print(await session.run("Which build failed?"))
        else:
            turn = await session.turn(saved["turn"])
            print(await turn.result())


if __name__ == "__main__":
    asyncio.run(main())
