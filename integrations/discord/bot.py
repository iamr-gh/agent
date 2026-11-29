"""Single-owner Discord frontend. Start with the private venv described in docs/DISCORD.md."""
import asyncio
from collections import deque
from contextlib import contextmanager, suppress
import io
import json
import os
from pathlib import Path
import sqlite3
import sys
import tempfile

from runner import Busy, Runs, worker

import discord
from discord import app_commands

OWNER_ID = 383714960498229250
WORKSPACE = Path(__file__).resolve().parents[2]
BINARY = WORKSPACE / "target/release/ag"
CONFIG = Path.home() / ".config/agent/discord.env"
STATE = Path.home() / ".agent/discord"
RELOAD_NOTICE = "The bot is reloading after queued work finishes. This prompt was not queued; resend once it reconnects."
MESSAGE_LIMIT = 2000
DEFAULT_AUTO_APPROVE = True
DEFAULT_MAX_TURNS = 50


def read_token(path=CONFIG):
    stat = path.lstat()
    if not path.is_file() or path.is_symlink() or stat.st_uid != os.getuid() or stat.st_mode & 0o077:
        raise ValueError("Discord token file must be a private, user-owned regular file (chmod 600)")
    for line in path.read_text().splitlines():
        if line.startswith("DISCORD_BOT_TOKEN="):
            token = line.split("=", 1)[1].strip()
            if token:
                return token
    raise ValueError("DISCORD_BOT_TOKEN is missing or empty")


def worker_env():
    # Never pass the bot token to the model worker or its shell children.
    return {k: v for k, v in os.environ.items() if k != "DISCORD_BOT_TOKEN"}


def prompt_preview(prompt, limit):
    text = " ".join(prompt.split())
    return text if len(text) <= limit else text[:limit - 1].rstrip() + "…"


def answer_chunks(text):
    limit = MESSAGE_LIMIT
    start = 0
    while start < len(text):
        # Count UTF-16 units conservatively without cutting a supplementary character in half.
        chunk = text[start:start + limit].encode("utf-16-le")[:2 * limit].decode("utf-16-le", errors="ignore")
        if start + len(chunk) < len(text):
            # Prefer a line break, then a space, without making the message too short.
            midpoint = len(chunk) // 2
            boundary = chunk.rfind("\n", midpoint)
            if boundary == -1:
                boundary = chunk.rfind(" ", midpoint)
            if boundary != -1:
                chunk = chunk[:boundary + 1]
        start += len(chunk)
        if chunk.strip():
            yield chunk


class Approval(discord.ui.View):
    def __init__(self):
        super().__init__(timeout=120)
        self.allowed = False
        self.decided = False

    async def interaction_check(self, interaction):
        if interaction.user.id != OWNER_ID:
            await interaction.response.send_message("Not authorized.", ephemeral=True)
            return False
        return True

    async def decide(self, interaction, allowed):
        if self.decided or self.is_finished():
            await interaction.response.send_message("Approval already settled or expired.", ephemeral=True)
            return
        self.decided = True
        self.allowed = allowed
        for child in self.children:
            child.disabled = True
        await interaction.response.edit_message(view=self)
        self.stop()

    @discord.ui.button(label="Approve", style=discord.ButtonStyle.danger)
    async def approve(self, interaction, button):
        await self.decide(interaction, True)

    @discord.ui.button(label="Deny", style=discord.ButtonStyle.secondary)
    async def deny(self, interaction, button):
        await self.decide(interaction, False)


class AgentBot(discord.Client):
    def __init__(self):
        intents = discord.Intents.default()
        intents.message_content = True
        super().__init__(intents=intents, allowed_mentions=discord.AllowedMentions.none())
        self.tree = app_commands.CommandTree(self)
        self.runs = Runs()
        self.drains = {}
        self.opening = set()
        self.reloading = False
        self.restart_requested = False
        self.cockpit_connected = False
        self.cockpit_task = None
        STATE.mkdir(mode=0o700, parents=True, exist_ok=True)
        self.db = sqlite3.connect(STATE / "state.sqlite3")
        self.db.execute("CREATE TABLE IF NOT EXISTS sessions (thread INTEGER PRIMARY KEY, session TEXT)")
        # Old threads remain in manual mode; only new owner-created threads default to auto.
        columns = {row[1] for row in self.db.execute("PRAGMA table_info(sessions)")}
        if "auto_approve" not in columns:
            self.db.execute("ALTER TABLE sessions ADD COLUMN auto_approve INTEGER NOT NULL DEFAULT 0")
        if "max_turns" not in columns:
            self.db.execute("ALTER TABLE sessions ADD COLUMN max_turns INTEGER NOT NULL DEFAULT 25")
        if "workspace" not in columns:
            self.db.execute("ALTER TABLE sessions ADD COLUMN workspace TEXT")
        self.db.execute("CREATE TABLE IF NOT EXISTS seen (id INTEGER PRIMARY KEY)")
        self.db.commit()
        self.tree.command(name="agent", description="Start an agent thread in an existing local workspace")(self.start_session)
        self.tree.command(name="agent_stop", description="Cancel this thread's active turn and clear queued replies")(self.stop_turn)
        self.tree.command(name="agent_settings", description="Set approval mode and per-prompt model-call cap for this thread")(self.settings)
        self.tree.command(name="agent_status", description="Show this session's run status and workspace")(self.status)
        self.tree.command(name="agent_reload", description="Restart the bot after active and queued turns finish")(self.reload_after_drain)

    def publish_cockpit(self):
        """Publish observation only; no prompts, approvals, or worker control."""
        root = Path(os.environ.get("AGENT_HOME", Path.home() / ".agent")) / "sessions"
        threads = {}
        if self.cockpit_connected:
            for (key,) in self.db.execute("SELECT thread FROM sessions"):
                drain = self.drains.get(key)
                threads[str(key)] = {"state": self.runs.status(key), "queued": len(drain[1]) if drain else 0}
        data = {"version": 1, "connected": self.cockpit_connected,
                "sessions": str(root.resolve()), "threads": threads}
        with tempfile.NamedTemporaryFile(mode="w", dir=STATE, prefix=".cockpit-", delete=False) as tmp:
            path = Path(tmp.name)
            try:
                json.dump(data, tmp, separators=(",", ":"))
                tmp.close()
                path.replace(STATE / "cockpit.json")
            finally:
                path.unlink(missing_ok=True)

    def update_cockpit(self):
        # A failed optional heartbeat must not affect Discord execution.
        with suppress(OSError, sqlite3.Error, RuntimeError):
            self.publish_cockpit()

    async def cockpit_loop(self):
        while True:
            self.update_cockpit()
            await asyncio.sleep(2)

    async def setup_hook(self):
        await self.tree.sync()
        self.cockpit_task = asyncio.create_task(self.cockpit_loop())

    async def close(self):
        if self.cockpit_task is not None:
            self.cockpit_task.cancel()
            with suppress(asyncio.CancelledError):
                await self.cockpit_task
            self.cockpit_task = None
            self.cockpit_connected = False
            self.update_cockpit()
        await super().close()

    async def on_resumed(self):
        self.cockpit_connected = True
        self.update_cockpit()

    async def on_ready(self):
        self.cockpit_connected = True
        self.update_cockpit()
        print("Discord bot connected; /agent, /agent_stop, /agent_status, /agent_settings, /agent_reload registered.", flush=True)

    async def reload_after_drain(self, interaction: discord.Interaction):
        if interaction.user.id != OWNER_ID or interaction.guild is None:
            await interaction.response.send_message("Not authorized.", ephemeral=True)
            return
        if self.reloading:
            await interaction.response.send_message("Reload already scheduled; waiting for queued work to finish.", ephemeral=True)
            return
        self.reloading = True
        try:
            await interaction.response.send_message(
                "Reload scheduled. Active and queued turns will finish first. New prompts must be resent after reconnecting.",
                ephemeral=True,
            )
            # Admission is closed. An in-progress opener runs its drain in the same task.
            tasks = self.opening | {task for task, _ in self.drains.values()} | {
                run["task"] for run in self.runs.active.values()
            }
            if tasks:
                # Cancelling this wait must not cancel the turns.
                await asyncio.wait(tasks)
            # Closing the gateway lets Client.run return; set the intent first.
            self.restart_requested = True
            await self.close()
        finally:
            if not self.restart_requested:
                self.reloading = False

    def seen(self, event_id):
        inserted = self.db.execute("INSERT OR IGNORE INTO seen VALUES (?)", (event_id,)).rowcount
        self.db.commit()
        return not inserted

    @app_commands.describe(auto_approve="Allow shell and file changes without buttons (full local privileges)",
                           max_turns="Maximum model calls per prompt, not a tool-call or cost cap (1–100)")
    async def start_session(self, interaction: discord.Interaction, prompt: str,
                            auto_approve: bool = DEFAULT_AUTO_APPROVE,
                            max_turns: app_commands.Range[int, 1, 100] = DEFAULT_MAX_TURNS,
                            workspace: str = ""):
        if interaction.user.id != OWNER_ID or interaction.guild is None:
            await interaction.response.send_message("Not authorized; use your server.", ephemeral=True)
            return
        if self.reloading:
            await interaction.response.send_message(RELOAD_NOTICE, ephemeral=True)
            return
        if self.seen(interaction.id):
            await interaction.response.send_message("Already received.", ephemeral=True)
            return
        if not isinstance(interaction.channel, discord.TextChannel):
            await interaction.response.send_message("Use a text channel.", ephemeral=True)
            return
        try:
            root = Path(workspace).expanduser() if workspace else WORKSPACE
            if not root.is_absolute() or not root.is_dir():
                raise ValueError("Workspace must be an existing absolute directory.")
            root = root.resolve(strict=True)
        except (OSError, ValueError) as error:
            await interaction.response.send_message(str(error), ephemeral=True)
            return
        mode = ("Tools are approved automatically with full local privileges" if auto_approve
                else "I'll ask before running shell commands or changing files")
        preview = discord.utils.escape_markdown(prompt_preview(prompt, 240), ignore_links=False)
        with self.track_opening():
            await interaction.response.send_message(
                f"**Request:** {preview}\n\n"
                f"Reply in this thread to keep going. {mode}. Up to {max_turns} model calls per message. Not a sandbox.",
                allowed_mentions=discord.AllowedMentions.none(), suppress_embeds=True,
            )
            message = await interaction.original_response()
            await self.open_session(message, prompt, auto_approve, max_turns, root)

    @contextmanager
    def track_opening(self):
        task = asyncio.current_task()
        self.opening.add(task)
        try:
            yield
        finally:
            self.opening.remove(task)

    async def open_session(self, message, prompt, auto_approve, max_turns, root):
        title = prompt_preview(prompt, 60)
        thread = await message.create_thread(name=f"Agent: {title}" if title else "Agent session", auto_archive_duration=1440)
        request = f"**Request:**\n{prompt}"
        options = {"allowed_mentions": discord.AllowedMentions.none(), "suppress_embeds": True}
        if len(request.encode("utf-16-le")) <= 2 * MESSAGE_LIMIT:
            opener = await thread.send(request, **options)
        else:
            opener = await thread.send(
                "**Request:** Full prompt attached.",
                file=discord.File(io.BytesIO(prompt.encode("utf-8")), filename="prompt.txt"), **options,
            )
        self.db.execute("INSERT INTO sessions (thread, session, auto_approve, max_turns, workspace) VALUES (?, NULL, ?, ?, ?)",
                        (thread.id, int(auto_approve), max_turns, str(root)))
        self.db.commit()
        await self.enqueue(thread, prompt, opener)

    @app_commands.describe(auto_approve="Allow shell and file changes without buttons (full local privileges)",
                           max_turns="Maximum model calls per prompt (1–100); resets on each reply")
    async def settings(self, interaction: discord.Interaction, auto_approve: bool,
                       max_turns: app_commands.Range[int, 1, 100]):
        if interaction.user.id != OWNER_ID or interaction.guild is None:
            await interaction.response.send_message("Not authorized.", ephemeral=True)
            return
        thread_id = interaction.channel_id
        if not self.db.execute("SELECT 1 FROM sessions WHERE thread=?", (thread_id,)).fetchone():
            await interaction.response.send_message("Use this command inside an agent thread.", ephemeral=True)
            return
        if self.runs.status(thread_id) != "idle":
            await interaction.response.send_message("Wait for this turn to finish or cancel it before changing settings.", ephemeral=True)
            return
        self.db.execute("UPDATE sessions SET auto_approve=?, max_turns=? WHERE thread=?",
                        (int(auto_approve), max_turns, thread_id))
        self.db.commit()
        mode = "Automatic approvals (full local privileges)" if auto_approve else "Approval buttons"
        await interaction.response.send_message(f"{mode} · {max_turns} model calls per prompt. The cap resets on each reply; not a sandbox.")

    async def on_message(self, message):
        if message.author.bot or message.author.id != OWNER_ID or message.guild is None:
            return
        if isinstance(message.channel, discord.TextChannel):
            await self.start_from_mention(message)
            return
        if not isinstance(message.channel, discord.Thread) or not message.content.strip():
            return
        if not self.db.execute("SELECT 1 FROM sessions WHERE thread=?", (message.channel.id,)).fetchone():
            return
        if self.reloading:
            await message.channel.send(RELOAD_NOTICE)
            return
        if self.seen(message.id):
            return
        await self.enqueue(message.channel, message.content, message)

    async def start_from_mention(self, message):
        if self.user is None:
            return
        text = message.content.lstrip()
        for prefix in (f"<@{self.user.id}>", f"<@!{self.user.id}>"):
            if text.startswith(prefix):
                prompt = text[len(prefix):].lstrip()
                break
        else:
            return
        if not prompt:
            return
        if self.reloading:
            await message.channel.send(RELOAD_NOTICE)
            return
        if self.seen(message.id):
            return
        with self.track_opening():
            await self.open_session(message, prompt, DEFAULT_AUTO_APPROVE, DEFAULT_MAX_TURNS, WORKSPACE)

    async def enqueue(self, thread, prompt, message):
        if thread.id in self.drains:
            task, pending = self.drains[thread.id]
            if task.cancelling():
                await thread.send("This thread is still stopping. Resend when ready.")
            else:
                pending.append((prompt, message))
            return
        # Keep later replies in the thread FIFO until the head finishes its turn.
        pending = deque()
        self.drains[thread.id] = (asyncio.current_task(), pending)
        try:
            while await self.submit(thread, prompt, message) and pending:
                prompt, message = pending.popleft()
        finally:
            self.drains.pop(thread.id)
        if pending:
            await thread.send(f"Cleared {len(pending)} queued replies because work stopped. Resend them when ready.")

    async def submit(self, thread, prompt, message=None):
        row = self.db.execute("SELECT workspace FROM sessions WHERE thread=?", (thread.id,)).fetchone()
        try:
            return await self.runs.submit(
                thread.id, row[0] or WORKSPACE, lambda: self.run_turn(thread, prompt, message),
                on_wait=lambda position: self.notify_checkout_wait(thread, position),
            )
        except (Busy, OSError) as error:
            await thread.send(f"Not started: {error} Resend when ready.")
            return False

    async def notify_checkout_wait(self, thread, position, *, after_quota=False):
        reason = "Ready to retry after the Codex usage pause, but the checkout is occupied" if after_quota else "Waiting for this checkout"
        with suppress(discord.HTTPException, OSError, asyncio.TimeoutError):
            await asyncio.wait_for(thread.send(
                f"**{reason}.** Queued at #{position}; no need to resend. "
                "Use `/agent_status` for the current position or `/agent_stop` to cancel."
            ), timeout=3)

    async def run_turn(self, thread, prompt, message):
        try:
            if message is not None:
                with suppress(discord.HTTPException, OSError):
                    await asyncio.wait_for(message.add_reaction("⏳"), timeout=3)
            reference = (message.to_reference(fail_if_not_exists=False)
                         if message is not None and message.channel.id == thread.id else None)
            return await self.execute(thread, prompt, reference=reference)
        finally:
            if message is not None and self.user is not None:
                with suppress(discord.HTTPException, OSError):
                    await asyncio.wait_for(message.remove_reaction("⏳", self.user), timeout=3)

    async def status(self, interaction: discord.Interaction):
        if interaction.user.id != OWNER_ID or interaction.guild is None:
            await interaction.response.send_message("Not authorized.", ephemeral=True)
            return
        row = self.db.execute("SELECT workspace FROM sessions WHERE thread=?", (interaction.channel_id,)).fetchone()
        drain = self.drains.get(interaction.channel_id)
        queued = len(drain[1]) if drain else 0
        if row is None:
            await interaction.response.send_message("Use this command inside an agent thread.", ephemeral=True)
            return
        key = interaction.channel_id
        text = f"{self.runs.status(key)} · {queued} queued replies in this thread · {row[0] or WORKSPACE}"
        position = self.runs.queue_position(key)
        if position is not None:
            text += f"\nCheckout queue: #{position}"
            owner = self.runs.checkout_owner(self.runs.active[key]["workspace"])
            if owner is not None:
                text += f" · held by <#{owner}> ({self.runs.status(owner)})"
            elif position > 1:
                text += " · earlier turns are ahead"
            else:
                text += " · next to start"
        elif self.runs.active.get(key, {}).get("owns_checkout"):
            text += "\nThis thread holds the checkout."
        await interaction.response.send_message(text, ephemeral=True)

    async def stop_turn(self, interaction: discord.Interaction):
        if interaction.user.id != OWNER_ID or interaction.guild is None:
            await interaction.response.send_message("Not authorized.", ephemeral=True)
            return
        waiting_to_start = self.runs.status(interaction.channel_id) == "waiting for checkout"
        cancelled, cleared = self.cancel_thread(interaction.channel_id)
        if cancelled:
            notice = ("Removed this thread's waiting turn from the checkout queue." if waiting_to_start
                      else "Cancelling this thread. Completed changes are not rolled back.")
            await interaction.response.send_message(f"{notice} Cleared {cleared} queued replies.", ephemeral=True)
        else:
            await interaction.response.send_message("No active turn.", ephemeral=True)

    def cancel_thread(self, thread_id):
        drain = self.drains.get(thread_id)
        if drain is None:
            return self.runs.cancel(thread_id), 0
        task, pending = drain
        cleared = len(pending)
        pending.clear()
        # Don't interrupt subprocess or reaction cleanup with a second cancellation.
        if not task.cancelling():
            task.cancel()
        return True, cleared

    async def on_disconnect(self):
        self.cockpit_connected = False
        self.update_cockpit()
        # No unobserved work or pending approval survives loss of Discord connectivity.
        for thread_id in self.drains.keys() | self.runs.active.keys():
            self.cancel_thread(thread_id)

    async def execute(self, thread, prompt, *, reference=None):
        reply = {"reference": reference, "mention_author": False} if reference is not None else {}
        view = None
        try:
            saved, auto_approve, max_turns, workspace = self.db.execute(
                "SELECT session, auto_approve, max_turns, workspace FROM sessions WHERE thread=?", (thread.id,)).fetchone()
            if auto_approve not in (0, 1) or not isinstance(max_turns, int) or not 1 <= max_turns <= 100:
                raise ValueError("Invalid saved permission policy")
            payload = {"prompt": prompt, "session": saved, "auto_approve": bool(auto_approve), "max_turns": max_turns,
                       "presentation": "\nDiscord presentation: reply directly and conversationally. For project work, mention relevant changes, checks, and blockers without a fixed template or tool-by-tool narration. Match the level of detail to the request. Never omit important failures or risks."}
            async with worker(BINARY, workspace or WORKSPACE, worker_env(), STATE, thread.id, payload) as handle:
                done = False
                limited = False
                answered = False
                async for event in handle.events():
                    self.runs.event(thread.id, event)
                    kind = event.get("type")
                    if kind == "session":
                        self.db.execute("UPDATE sessions SET session=? WHERE thread=?", (event["id"], thread.id))
                        self.db.commit()
                    elif kind == "answer":
                        answer = event.get("text", "")
                        for index, chunk in enumerate(answer_chunks(answer)):
                            await thread.send(chunk, **(reply if index == 0 else {}))
                            answered = True
                    elif kind == "approval":
                        view = Approval()
                        arguments = json.dumps({"tool": event["name"], "arguments": event["args"]}, indent=2, ensure_ascii=False)
                        message = await thread.send(
                            "Allow this exact action with this machine's user privileges? Review the attached complete arguments. Expires in 2 minutes.",
                            file=discord.File(io.BytesIO(arguments.encode()), filename="approval.json"), view=view,
                        )
                        await view.wait()
                        for child in view.children:
                            child.disabled = True
                        await message.edit(content="Approved." if view.allowed else "Denied or expired.", view=view)
                        await handle.send({"approve": view.allowed})
                        self.runs.event(thread.id, {"type": "running"})
                        view = None
                    elif kind == "quota_paused":
                        await thread.send(f"**Codex usage exhausted — waiting.** {event['message']}")
                    elif kind == "quota_resumed":
                        await thread.send(f"**Codex usage restored.** {event['message']}")
                    elif kind == "quota_login":
                        await thread.send(event["message"])
                    elif kind == "quota_ready":
                        await self.runs.reserve_after_quota(
                            thread.id, on_wait=lambda position: self.notify_checkout_wait(thread, position, after_quota=True)
                        )
                        await handle.send({"resume": True})
                    elif kind == "limit":
                        limited = True
                    elif kind == "done":
                        done = True
                code = await handle.process.wait()
                if not done or code != 0:
                    await thread.send(
                        f"Turn stopped with an error (worker exit {code}). Saved context is retained; inspect local state before retrying. "
                        f"Private local diagnostic: ~/.agent/discord/{Path(handle.diagnostic.name).name} (not uploaded)."
                    )
                    return False
                if limited:
                    await thread.send(f"Stopped at the {max_turns}-model-call cap. Completed changes remain; reply to continue with a fresh budget.", **reply)
                elif not answered:
                    await thread.send("I finished, but didn't get a reply to share.", **reply)
            return True
        except asyncio.CancelledError:
            try:
                await thread.send("Cancelled. Effects may remain; inspect state before retrying.")
            except discord.HTTPException:
                pass
            raise
        except (OSError, ValueError, discord.HTTPException):
            try:
                await thread.send("Discord/worker error. Work stopped; saved context is retained.")
            except discord.HTTPException:
                pass
            return False
        finally:
            if view is not None:
                view.stop()


def main():
    os.umask(0o077)
    token = read_token()
    client = AgentBot()
    try:
        client.run(token, log_handler=None)
    except discord.PrivilegedIntentsRequired:
        raise SystemExit("Enable Message Content Intent in Developer Portal > Bot > Privileged Gateway Intents for this token's application, save, then restart.") from None
    except discord.LoginFailure:
        raise SystemExit("Discord rejected the bot token. Update the private discord.env file, then restart.") from None
    finally:
        client.db.close()
    if client.restart_requested:
        print("Discord queue drained; restarting with updated code.", flush=True)
        os.execv(sys.executable, sys.orig_argv)


if __name__ == "__main__":
    main()
