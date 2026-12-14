"""A worker for a trusted application backend. Only the host needs model access."""
import asyncio
import os

from ansi import Runtime, TurnFailed


async def observe(turn):
    previous = None
    while True:
        status = await turn.status()
        if status != previous:
            print(status, flush=True)
            previous = status
        if status not in ("queued", "running"):
            return await turn.result()
        await asyncio.sleep(0.5)


async def run(endpoint, prompt, timeout=60):
    async with Runtime.connect(endpoint) as runtime:
        session = await runtime.spawn(agent="builds")
        turn = await session.send(prompt)
        print(f"session {session.id} turn {turn.id}", flush=True)
        try:
            return await asyncio.wait_for(observe(turn), timeout)
        except asyncio.TimeoutError:
            await turn.cancel()
            raise


if __name__ == "__main__":
    try:
        answer = asyncio.run(run(
            os.getenv("ANSI_ENDPOINT", "127.0.0.1:5640"),
            "Build 41 failed. Build 42 passed. Which build passed?",
        ))
        print(answer)
    except asyncio.TimeoutError:
        raise SystemExit("Deadline reached. Requested cancellation of this turn.")
    except TurnFailed as error:
        raise SystemExit(str(error)) from error
