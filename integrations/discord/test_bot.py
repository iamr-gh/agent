"""Offline adapter tests: no Discord connection, credentials, or model calls."""
import asyncio
import json
import os
from pathlib import Path
import signal
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import AsyncMock, call, patch

import bot


class ConfigTests(unittest.TestCase):
    def test_private_token_file(self):
        with tempfile.TemporaryDirectory() as root:
            path = Path(root) / "discord.env"
            path.write_text("# comment\nDISCORD_BOT_TOKEN=synthetic-test-token\n")
            path.chmod(0o600)
            self.assertEqual(bot.read_token(path), "synthetic-test-token")
            path.chmod(0o644)
            with self.assertRaises(ValueError):
                bot.read_token(path)
            path.chmod(0o600)
            link = Path(root) / "link"
            link.symlink_to(path)
            with self.assertRaises(ValueError):
                bot.read_token(link)
            path.write_text("DISCORD_BOT_TOKEN=\n")
            with self.assertRaises(ValueError):
                bot.read_token(path)

    def test_worker_does_not_inherit_token(self):
        with patch.dict(os.environ, {"DISCORD_BOT_TOKEN": "synthetic"}):
            self.assertNotIn("DISCORD_BOT_TOKEN", bot.worker_env())


class LaunchTests(unittest.TestCase):
    def test_main_reexecs_with_original_invocation_only_on_reload(self):
        for restart in (False, True):
            with self.subTest(restart=restart), patch.object(bot, "AgentBot") as make_client, \
                    patch.object(bot, "read_token", return_value="synthetic"), patch.object(bot.os, "umask"), \
                    patch.object(bot.os, "execv") as execv, patch("builtins.print"):
                client = make_client.return_value
                client.restart_requested = restart
                bot.main()
                self.assertEqual(client.mock_calls, [call.run("synthetic", log_handler=None), call.db.close()])
                if restart:
                    execv.assert_called_once_with(bot.sys.executable, bot.sys.orig_argv)
                else:
                    execv.assert_not_called()


class AnswerChunkTests(unittest.TestCase):
    def test_short_and_exact_limit_answers_stay_in_one_message(self):
        for text in ("a " * 901, "x" * 2000, "😀" * 1000):
            self.assertEqual(list(bot.answer_chunks(text)), [text])

    def test_split_does_not_cut_emoji_in_half(self):
        first = "x" * 1999
        second = "😀" * 10
        self.assertEqual(list(bot.answer_chunks(first + second)), [first, second])

    def test_prefers_space_over_splitting_a_word(self):
        first = "x" * 1997 + " "
        second = "word"
        self.assertEqual(list(bot.answer_chunks(first + second)), [first, second])


class AdapterTests(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.state = patch.object(bot, "STATE", Path(self.temp.name))
        self.state.start()
        self.client = bot.AgentBot()
        self.thread = SimpleNamespace(id=1234, send=AsyncMock())
        self.client.db.execute("INSERT INTO sessions (thread, session) VALUES (?, NULL)", (self.thread.id,))
        self.client.db.commit()

    async def asyncTearDown(self):
        await self.client.close()
        self.client.db.close()
        self.state.stop()
        self.temp.cleanup()

    def interaction(self, owner=bot.OWNER_ID):
        return SimpleNamespace(user=SimpleNamespace(id=owner), guild=object(), channel_id=self.thread.id,
                               response=SimpleNamespace(send_message=AsyncMock(), edit_message=AsyncMock()))

    async def test_cockpit_status_tracks_connection_and_never_contains_queue_text(self):
        path = bot.STATE / "cockpit.json"
        key = self.thread.id
        with patch.object(self.client.tree, "sync", AsyncMock()), \
                patch.object(self.client.runs, "status", return_value="awaiting approval"), \
                patch.object(self.client, "cancel_thread") as cancel, patch("builtins.print"):
            await self.client.setup_hook()
            task = self.client.cockpit_task
            await asyncio.sleep(0)
            self.assertFalse(json.loads(path.read_text())["connected"])
            self.client.drains[key] = (None, ["private prompt"])
            await self.client.on_ready()
            live = json.loads(path.read_text())
            self.assertTrue(live["connected"])
            self.assertEqual(live["threads"], {str(key): {"state": "awaiting approval", "queued": 1}})
            self.assertNotIn("private prompt", path.read_text())
            self.assertEqual(path.stat().st_mode & 0o777, 0o600)
            await self.client.on_disconnect()
            cancel.assert_called_once_with(key)
            self.assertEqual(json.loads(path.read_text())["threads"], {})
            await self.client.on_resumed()
            self.assertTrue(json.loads(path.read_text())["connected"])
            self.client.drains.clear()
            await self.client.close()
            self.assertTrue(task.cancelled())
            self.assertFalse(json.loads(path.read_text())["connected"])

    async def test_only_owner_can_start_stop_or_approve(self):
        interaction = self.interaction(42)
        await self.client.start_session(interaction, "hello")
        await self.client.stop_turn(interaction)
        await self.client.settings(interaction, True, 10)
        view = bot.Approval()
        self.assertFalse(await view.interaction_check(interaction))
        self.assertEqual(interaction.response.send_message.await_count, 4)
        self.assertFalse(view.allowed)
        view.stop()

    async def test_existing_threads_default_to_manual_and_new_command_defaults_to_auto(self):
        row = self.client.db.execute("SELECT auto_approve, max_turns FROM sessions WHERE thread=?", (self.thread.id,)).fetchone()
        self.assertEqual(row, (0, 25))
        parameters = {param.name: param for param in self.client.tree.get_command("agent").parameters}
        self.assertIs(parameters["auto_approve"].default, True)
        self.assertEqual(parameters["max_turns"].default, 50)
        self.assertEqual(parameters["max_turns"].min_value, 1)
        self.assertEqual(parameters["max_turns"].max_value, 100)

    async def test_start_posts_full_prompt_in_thread_before_enqueueing(self):
        interaction = self.interaction()
        interaction.id = 5678
        self.thread.id = 4321  # The new thread has no saved session yet.
        parent = SimpleNamespace(create_thread=AsyncMock(return_value=self.thread))
        interaction.original_response = AsyncMock(return_value=parent)
        interaction.channel = SimpleNamespace()
        prompt = "Fix **links**\n" + "x" * 300

        async def enqueue_after_prompt(thread, text, message):
            thread.send.assert_awaited_once()

        with patch.object(bot.discord, "TextChannel", SimpleNamespace), \
                patch.object(self.client, "enqueue", side_effect=enqueue_after_prompt) as enqueue:
            await self.client.start_session(interaction, prompt, max_turns=7)
        parent.create_thread.assert_awaited_once_with(
            name="Agent: Fix **links** " + "x" * 45 + "…", auto_archive_duration=1440)
        interaction.response.send_message.assert_awaited_once()
        notice = interaction.response.send_message.await_args.args[0]
        self.assertIn("full local privileges", notice)
        self.assertIn("7 model calls", notice)
        self.assertIn(r"**Request:** Fix \*\*links\*\*", notice)
        self.assertTrue(notice.splitlines()[0].endswith("…"))
        self.assertFalse(interaction.response.send_message.await_args.kwargs["allowed_mentions"].everyone)
        enqueue.assert_awaited_once_with(self.thread, prompt, self.thread.send.return_value)
        self.assertEqual(self.thread.send.await_args.args, (f"**Request:**\n{prompt}",))
        options = self.thread.send.await_args.kwargs
        self.assertEqual(options["allowed_mentions"].to_dict(), {"parse": []})
        self.assertTrue(options["suppress_embeds"])

    async def test_oversize_opening_prompt_is_attached_in_full(self):
        self.thread.id = 4321
        parent = SimpleNamespace(create_thread=AsyncMock(return_value=self.thread))
        prompt = "😀" * 1000 + "\n\n@everyone\n"
        with patch.object(self.client, "enqueue", AsyncMock()) as enqueue:
            await self.client.open_session(parent, prompt, True, 7, bot.WORKSPACE)
        self.thread.send.assert_awaited_once()
        self.assertEqual(self.thread.send.await_args.args, ("**Request:** Full prompt attached.",))
        attachment = self.thread.send.await_args.kwargs["file"]
        try:
            self.assertEqual(attachment.filename, "prompt.txt")
            self.assertEqual(attachment.fp.read().decode("utf-8"), prompt)
        finally:
            attachment.close()
        enqueue.assert_awaited_once_with(self.thread, prompt, self.thread.send.return_value)

    def mention_message(self, content):
        return SimpleNamespace(
            id=5678, content=content, author=SimpleNamespace(id=bot.OWNER_ID, bot=False),
            guild=object(), channel=SimpleNamespace(send=AsyncMock()),
            create_thread=AsyncMock(return_value=self.thread),
        )

    async def test_mention_opens_one_thread_with_default_policy(self):
        self.thread.id = 4321
        prompt = "Describe this project\nKeep it short."
        message = self.mention_message(f"<@!123> {prompt}")
        with patch.object(bot.discord, "TextChannel", SimpleNamespace), \
                patch.object(self.client._connection, "user", SimpleNamespace(id=123)), \
                patch.object(self.client, "enqueue", AsyncMock()) as enqueue:
            self.client.reloading = True
            await self.client.on_message(message)
            message.channel.send.assert_awaited_once_with(bot.RELOAD_NOTICE)
            message.create_thread.assert_not_awaited()
            self.client.reloading = False
            await self.client.on_message(message)
            await self.client.on_message(message)
        message.create_thread.assert_awaited_once_with(
            name="Agent: Describe this project Keep it short.", auto_archive_duration=1440)
        enqueue.assert_awaited_once_with(self.thread, prompt, self.thread.send.return_value)
        self.assertEqual(self.client.db.execute(
            "SELECT auto_approve, max_turns, workspace FROM sessions WHERE thread=?", (self.thread.id,)
        ).fetchone(), (1, 50, str(bot.WORKSPACE)))

    async def test_only_owner_bot_mentions_with_text_open_threads(self):
        messages = [self.mention_message(text) for text in (
            "Unaddressed prompt", "The agent is <@123>", "<@999> Wrong bot", "<@123>  ",
            "<@123> Not owner", "<@123> Bot message", "<@123> DM",
        )]
        messages[4].author.id = 42
        messages[5].author.bot = True
        messages[6].guild = None
        with patch.object(bot.discord, "TextChannel", SimpleNamespace), \
                patch.object(self.client._connection, "user", SimpleNamespace(id=123)):
            for message in messages:
                await self.client.on_message(message)
                message.create_thread.assert_not_awaited()
        self.assertEqual(self.client.db.execute("SELECT COUNT(*) FROM seen").fetchone(), (0,))

    async def test_owner_can_change_persistent_thread_policy(self):
        await self.client.settings(self.interaction(), True, 7)
        row = self.client.db.execute("SELECT auto_approve, max_turns FROM sessions WHERE thread=?", (self.thread.id,)).fetchone()
        self.assertEqual(row, (1, 7))
        other = bot.AgentBot()
        self.assertEqual(other.db.execute("SELECT auto_approve, max_turns FROM sessions WHERE thread=?", (self.thread.id,)).fetchone(), (1, 7))
        other.db.close()
        await other.close()
        self.client.runs.active[self.thread.id] = {"task": asyncio.current_task(), "workspace": bot.WORKSPACE, "state": "running"}
        await self.client.settings(self.interaction(), False, 3)
        self.assertEqual(self.client.db.execute("SELECT auto_approve, max_turns FROM sessions WHERE thread=?", (self.thread.id,)).fetchone(), (1, 7))

    async def test_legacy_database_migration_preserves_session_and_manual_mode(self):
        import sqlite3
        with tempfile.TemporaryDirectory() as root:
            db = sqlite3.connect(Path(root) / "state.sqlite3")
            db.execute("CREATE TABLE sessions (thread INTEGER PRIMARY KEY, session TEXT)")
            db.execute("INSERT INTO sessions VALUES (1, 'saved-context')")
            db.commit()
            db.close()
            with patch.object(bot, "STATE", Path(root)):
                migrated = bot.AgentBot()
            self.assertEqual(migrated.db.execute("SELECT session, auto_approve, max_turns FROM sessions WHERE thread=1").fetchone(), ("saved-context", 0, 25))
            migrated.db.close()
            await migrated.close()

    async def test_approval_is_single_use(self):
        view = bot.Approval()
        interaction = self.interaction()
        await view.decide(interaction, True)
        await view.decide(interaction, False)
        self.assertTrue(view.allowed)
        interaction.response.edit_message.assert_awaited_once()
        interaction.response.send_message.assert_awaited_once()

    async def test_expired_approval_cannot_be_approved(self):
        view = bot.Approval()
        view.stop()
        await view.decide(self.interaction(), True)
        self.assertFalse(view.allowed)

    async def test_deduplication_survives_restart(self):
        self.assertFalse(self.client.seen(5678))
        self.assertTrue(self.client.seen(5678))
        other = bot.AgentBot()
        self.assertTrue(other.seen(5678))
        other.db.close()
        await other.close()

    async def test_discord_client_start_is_not_shadowed_by_command(self):
        with patch.object(self.client, "login", AsyncMock()) as login, patch.object(self.client, "connect", AsyncMock()) as connect:
            await self.client.start("synthetic-token", reconnect=True)
        login.assert_awaited_once_with("synthetic-token")
        connect.assert_awaited_once_with(reconnect=True)

    async def test_reload_drains_checkout_and_thread_queues_before_closing(self):
        busy = SimpleNamespace(id=4567, send=AsyncMock())
        self.client.db.execute("INSERT INTO sessions (thread) VALUES (?)", (busy.id,))
        started, release, waiting, scheduled = [asyncio.Event() for _ in range(4)]
        self.thread.send.side_effect = lambda *_: waiting.set()
        turns = []

        async def run_turn(thread, prompt, message):
            turns.append(prompt)
            if thread is busy:
                started.set()
                await release.wait()
            return True

        interaction = self.interaction()
        interaction.response.send_message.side_effect = lambda *args, **kwargs: scheduled.set()
        with patch.object(bot.discord, "Thread", SimpleNamespace), \
                patch.object(self.client, "run_turn", side_effect=run_turn), \
                patch.object(self.client, "close", AsyncMock()) as close:
            holder = asyncio.create_task(self.client.enqueue(busy, "active", None))
            await asyncio.wait_for(started.wait(), 2)
            waiter = asyncio.create_task(self.client.on_message(self.message(1, "checkout queue")))
            await asyncio.wait_for(waiting.wait(), 2)
            await self.client.on_message(self.message(2, "thread queue"))
            reload = asyncio.create_task(self.client.reload_after_drain(interaction))
            await asyncio.wait_for(scheduled.wait(), 2)
            try:
                await self.client.on_message(self.message(3, "too late"))
                self.thread.send.assert_awaited_with(bot.RELOAD_NOTICE)
                self.assertIsNone(self.client.db.execute("SELECT 1 FROM seen WHERE id=3").fetchone())
                opener = self.interaction()
                await self.client.start_session(opener, "too late")
                opener.response.send_message.assert_awaited_once_with(bot.RELOAD_NOTICE, ephemeral=True)
                duplicate = self.interaction()
                await self.client.reload_after_drain(duplicate)
                self.assertIn("already scheduled", duplicate.response.send_message.await_args.args[0])
                self.assertEqual(turns, ["active"])
                close.assert_not_awaited()
            finally:
                release.set()
                await asyncio.wait_for(asyncio.gather(holder, waiter, reload), 2)
            self.assertEqual(turns, ["active", "checkout queue", "thread queue"])
            self.assertTrue(self.client.restart_requested)
            close.assert_awaited_once()

    async def test_reload_waits_for_slash_command_opening_a_thread(self):
        opening, release, scheduled = [asyncio.Event() for _ in range(3)]
        opener = self.interaction()
        opener.id = 5678
        opener.channel = SimpleNamespace()
        parent = SimpleNamespace()
        new_thread = SimpleNamespace(id=4321, send=AsyncMock())

        async def create_thread(**kwargs):
            opening.set()
            await release.wait()
            return new_thread

        parent.create_thread = create_thread
        opener.original_response = AsyncMock(return_value=parent)
        interaction = self.interaction()
        interaction.response.send_message.side_effect = lambda *args, **kwargs: scheduled.set()
        with patch.object(bot.discord, "TextChannel", SimpleNamespace), \
                patch.object(self.client, "run_turn", AsyncMock(return_value=True)) as run, \
                patch.object(self.client, "close", AsyncMock()) as close:
            start = asyncio.create_task(self.client.start_session(opener, "accepted"))
            await asyncio.wait_for(opening.wait(), 2)
            reload = asyncio.create_task(self.client.reload_after_drain(interaction))
            try:
                await asyncio.wait_for(scheduled.wait(), 2)
                close.assert_not_awaited()
            finally:
                release.set()
                await asyncio.wait_for(asyncio.gather(start, reload), 2)
            run.assert_awaited_once_with(new_thread, "accepted", new_thread.send.return_value)
            close.assert_awaited_once()

    async def test_reload_requires_owner_in_server(self):
        for interaction in (self.interaction(42), self.interaction()):
            if interaction.user.id == bot.OWNER_ID:
                interaction.guild = None
            await self.client.reload_after_drain(interaction)
            interaction.response.send_message.assert_awaited_once_with("Not authorized.", ephemeral=True)
        self.assertFalse(self.client.reloading)
        self.assertFalse(self.client.restart_requested)

    async def test_disconnect_cancels_active_task(self):
        task = asyncio.create_task(asyncio.sleep(100))
        self.client.runs.active[self.thread.id] = {"task": task, "workspace": bot.WORKSPACE, "state": "running"}
        await self.client.on_disconnect()
        with self.assertRaises(asyncio.CancelledError):
            await task
        self.client.runs.active.clear()

    async def test_stop_is_scoped_to_current_thread_and_status_is_owner_only(self):
        task = asyncio.create_task(asyncio.sleep(100))
        self.client.runs.active[999] = {"task": task, "workspace": bot.WORKSPACE, "state": "running"}
        interaction = self.interaction()
        await self.client.stop_turn(interaction)
        self.assertFalse(task.cancelled())
        self.assertIn("No active", interaction.response.send_message.call_args.args[0])
        interaction = self.interaction(42)
        await self.client.status(interaction)
        self.assertEqual(interaction.response.send_message.call_args.args[0], "Not authorized.")
        interaction = self.interaction()
        await self.client.status(interaction)
        self.assertIn("idle", interaction.response.send_message.call_args.args[0])
        self.client.runs.cancel_all()
        with self.assertRaises(asyncio.CancelledError):
            await task
        self.client.runs.active.clear()

    def message(self, id, content, owner=bot.OWNER_ID):
        return SimpleNamespace(id=id, content=content, author=SimpleNamespace(id=owner, bot=False),
                               guild=object(), channel=self.thread, add_reaction=AsyncMock(),
                               remove_reaction=AsyncMock(), to_reference=lambda **kwargs: id)

    async def test_followups_run_in_order_with_separate_reactions_and_references(self):
        first, second, third = [self.message(i, str(i)) for i in range(1, 4)]
        started, release = asyncio.Event(), asyncio.Event()
        self.client._connection.user = object()

        async def execute(thread, prompt, *, reference):
            message = [first, second, third][reference - 1]
            message.add_reaction.assert_awaited_once_with("⏳")
            message.remove_reaction.assert_not_awaited()
            if reference == 1:
                started.set()
                await release.wait()
            else:
                [first, second][reference - 2].remove_reaction.assert_awaited_once()
            return True

        with patch.object(bot.discord, "Thread", SimpleNamespace), patch.object(self.client, "execute", side_effect=execute) as run:
            task = asyncio.create_task(self.client.on_message(first))
            try:
                await asyncio.wait_for(started.wait(), 2)
                for message in (second, second, self.message(9, "ignored", owner=42), third):
                    await self.client.on_message(message)
                interaction = self.interaction()
                await self.client.status(interaction)
                self.assertIn("2 queued", interaction.response.send_message.await_args.args[0])
                second.add_reaction.assert_not_awaited()
                third.add_reaction.assert_not_awaited()
            finally:
                release.set()
                await asyncio.wait_for(task, 2)
        self.assertEqual([(call.args[1], call.kwargs["reference"]) for call in run.await_args_list],
                         [("1", 1), ("2", 2), ("3", 3)])
        third.remove_reaction.assert_awaited_once_with("⏳", self.client.user)
        self.thread.send.assert_not_awaited()
        self.assertFalse(self.client.drains)

    async def test_checkout_queue_notice_status_and_stop(self):
        holder = 4567
        blocker, noticed = asyncio.Event(), asyncio.Event()
        self.thread.send.side_effect = lambda *_: noticed.set()
        workspace = self.temp.name
        self.client.db.execute("UPDATE sessions SET workspace=? WHERE thread=?", (workspace, self.thread.id))
        runs = self.client.runs
        owner = asyncio.create_task(runs.submit(holder, workspace, blocker.wait))
        with patch.object(self.client, "run_turn", new_callable=AsyncMock) as run:
            waiter = asyncio.create_task(self.client.enqueue(self.thread, "queued prompt", None))
            try:
                await asyncio.wait_for(noticed.wait(), 2)
                self.assertIn("Queued at #1; no need to resend", self.thread.send.await_args.args[0])
                self.thread.send.assert_awaited_once()
                runs.event(holder, {"type": "approval"})
                await self.client.enqueue(self.thread, "later reply", None)
                interaction = self.interaction()
                await self.client.status(interaction)
                status = interaction.response.send_message.await_args.args[0]
                self.assertIn("1 queued replies in this thread", status)
                self.assertIn("Checkout queue: #1 · held by <#4567> (awaiting approval)", status)
                await self.client.stop_turn(interaction)
                notice = interaction.response.send_message.await_args.args[0]
                self.assertIn("checkout queue", notice)
                self.assertIn("Cleared 1 queued", notice)
                with self.assertRaises(asyncio.CancelledError):
                    await asyncio.wait_for(waiter, 2)
                self.assertIsNone(runs.queue_position(self.thread.id))
                self.assertFalse(owner.done())
                self.assertFalse(self.client.drains)
                run.assert_not_awaited()
            finally:
                blocker.set()
                if not waiter.done():
                    waiter.cancel()
                await asyncio.gather(owner, waiter, return_exceptions=True)

    async def test_stop_and_disconnect_discard_queued_replies(self):
        for disconnect in (False, True):
            with self.subTest(disconnect=disconnect):
                active, waiting = self.message(1, "active"), self.message(2, "waiting")
                self.client._connection.user = object()
                started = asyncio.Event()

                async def execute(*args, **kwargs):
                    started.set()
                    await asyncio.Future()

                with patch.object(self.client, "execute", side_effect=execute) as run:
                    task = asyncio.create_task(self.client.enqueue(self.thread, active.content, active))
                    try:
                        await asyncio.wait_for(started.wait(), 2)
                        await self.client.enqueue(self.thread, waiting.content, waiting)
                        if disconnect:
                            await self.client.on_disconnect()
                        else:
                            interaction = self.interaction()
                            await self.client.stop_turn(interaction)
                            self.assertIn("Cleared 1 queued", interaction.response.send_message.await_args.args[0])
                        with self.assertRaises(asyncio.CancelledError):
                            await asyncio.wait_for(task, 2)
                    finally:
                        if not task.done():
                            task.cancel()
                            await asyncio.gather(task, return_exceptions=True)
                run.assert_awaited_once()
                waiting.add_reaction.assert_not_awaited()
                active.remove_reaction.assert_awaited_once_with("⏳", self.client.user)
                self.assertFalse(self.client.drains)
                self.assertFalse(self.client.runs.active)

    async def test_missing_reaction_permissions_do_not_stop_turn(self):
        message = self.message(1, "go")
        self.client._connection.user = object()
        error = bot.discord.Forbidden(SimpleNamespace(status=403, reason="Forbidden"), "Missing permissions")
        message.add_reaction.side_effect = message.remove_reaction.side_effect = error
        with patch.object(self.client, "execute", AsyncMock(return_value=True)) as run:
            await self.client.enqueue(self.thread, message.content, message)
        run.assert_awaited_once_with(self.thread, "go", reference=1)
        self.thread.send.assert_not_awaited()

    async def test_saved_workspace_and_generic_entry_point_reach_worker(self):
        self.client.db.execute("UPDATE sessions SET workspace=?", (self.temp.name,))
        stream = asyncio.StreamReader()
        stream.feed_eof()
        process = SimpleNamespace(stdout=stream, returncode=0, wait=AsyncMock(return_value=0),
                                  stdin=SimpleNamespace(write=lambda _: None, drain=AsyncMock()))
        with patch.object(asyncio, "create_subprocess_exec", AsyncMock(return_value=process)) as spawn:
            await self.client.execute(self.thread, "task")
        self.assertEqual(spawn.call_args.args[1], "--worker")
        self.assertEqual(spawn.call_args.kwargs["cwd"], self.temp.name)

    async def test_worker_protocol_and_session_recovery(self):
        stream = asyncio.StreamReader()
        for event in [{"type": "session", "id": "test-session"},
                      {"type": "answer", "text": "hello"}, {"type": "done"}]:
            stream.feed_data((json.dumps(event) + "\n").encode())
        stream.feed_eof()
        process = SimpleNamespace(stdout=stream, returncode=0, wait=AsyncMock(return_value=0),
                                  stdin=SimpleNamespace(write=lambda _: None, drain=AsyncMock()))
        with patch.object(asyncio, "create_subprocess_exec", AsyncMock(return_value=process)) as spawn:
            await self.client.execute(self.thread, "task")
            self.assertNotIn("DISCORD_BOT_TOKEN", spawn.call_args.kwargs["env"])
        row = self.client.db.execute("SELECT session FROM sessions WHERE thread=1234").fetchone()
        self.assertEqual(row[0], "test-session")
        self.thread.send.assert_awaited_once_with("hello")

    async def test_long_and_empty_replies_link_to_the_prompt(self):
        reference = bot.discord.MessageReference(message_id=1, channel_id=self.thread.id, fail_if_not_exists=False)
        first = "é" * 1500 + "\n"
        second = "x" * 2000
        third = "tail"
        for chunks in ((first, second, third), (" \n",)):
            answer = "".join(chunks)
            with self.subTest(length=len(answer)):
                self.thread.send.reset_mock()
                stream = asyncio.StreamReader()
                for event in [{"type": "answer", "text": answer}, {"type": "done"}]:
                    stream.feed_data((json.dumps(event) + "\n").encode())
                stream.feed_eof()
                process = SimpleNamespace(stdout=stream, returncode=0, wait=AsyncMock(return_value=0),
                                          stdin=SimpleNamespace(write=lambda _: None, drain=AsyncMock()))
                with patch.object(asyncio, "create_subprocess_exec", AsyncMock(return_value=process)):
                    await self.client.execute(self.thread, "task", reference=reference)
                if answer.strip():
                    self.assertEqual(self.thread.send.await_args_list, [
                        call(first, reference=reference, mention_author=False), call(second), call(third),
                    ])
                else:
                    self.thread.send.assert_awaited_once_with("I finished, but didn't get a reply to share.",
                                                             reference=reference, mention_author=False)

    async def test_auto_policy_reaches_worker_and_limit_is_not_reported_as_failure(self):
        await self.client.settings(self.interaction(), True, 2)
        stream = asyncio.StreamReader()
        for event in [{"type": "limit", "max_turns": 2}, {"type": "done"}]:
            stream.feed_data((json.dumps(event) + "\n").encode())
        stream.feed_eof()
        writes = []
        process = SimpleNamespace(stdout=stream, returncode=0, wait=AsyncMock(return_value=0),
                                  stdin=SimpleNamespace(write=writes.append, drain=AsyncMock()))
        with patch.object(asyncio, "create_subprocess_exec", AsyncMock(return_value=process)):
            await self.client.execute(self.thread, "task")
        payload = json.loads(writes[0])
        self.assertIn("Discord presentation", payload.pop("presentation"))
        self.assertEqual(payload, {"prompt": "task", "session": None, "auto_approve": True, "max_turns": 2})
        self.assertIn("2-model-call cap", self.thread.send.call_args.args[0])

    async def test_corrupt_saved_policy_never_launches_worker(self):
        self.client.db.execute("UPDATE sessions SET max_turns=0")
        self.client.db.commit()
        with patch.object(asyncio, "create_subprocess_exec", AsyncMock()) as spawn:
            await self.client.execute(self.thread, "task")
        spawn.assert_not_awaited()

    async def test_worker_approval_returns_only_explicit_decision(self):
        for allowed in (False, True):
            with self.subTest(allowed=allowed):
                stream = asyncio.StreamReader()
                args = {"command": "printf 'test'"}
                for event in [{"type": "approval", "name": "shell", "args": args}, {"type": "done"}]:
                    stream.feed_data((json.dumps(event) + "\n").encode())
                stream.feed_eof()
                writes = []
                process = SimpleNamespace(stdout=stream, returncode=0, wait=AsyncMock(return_value=0),
                                          stdin=SimpleNamespace(write=writes.append, drain=AsyncMock()))
                view = SimpleNamespace(allowed=allowed, children=[], wait=AsyncMock())
                with patch.object(asyncio, "create_subprocess_exec", AsyncMock(return_value=process)), patch.object(bot, "Approval", return_value=view):
                    await self.client.execute(self.thread, "task")
                self.assertEqual(json.loads(writes[-1]), {"approve": allowed})
                approval_call = next(call for call in reversed(self.thread.send.call_args_list) if "file" in call.kwargs)
                self.assertEqual(json.loads(approval_call.kwargs["file"].fp.getvalue()), {"tool": "shell", "arguments": args})

    async def test_worker_failure_does_not_report_success(self):
        stream = asyncio.StreamReader()
        stream.feed_eof()
        process = SimpleNamespace(stdout=stream, returncode=1, wait=AsyncMock(return_value=1),
                                  stdin=SimpleNamespace(write=lambda _: None, drain=AsyncMock()))
        async def spawn(*args, **kwargs):
            diagnostic = kwargs["stderr"]
            self.assertEqual(os.stat(diagnostic.name).st_mode & 0o777, 0o600)
            diagnostic.write(b"synthetic private provider failure")
            diagnostic.flush()
            return process

        with patch.object(asyncio, "create_subprocess_exec", AsyncMock(side_effect=spawn)) as launch:
            await self.client.execute(self.thread, "task")
        diagnostic = launch.call_args.kwargs["stderr"]
        self.assertTrue(diagnostic.closed)
        self.assertEqual(Path(diagnostic.name).read_text(), "synthetic private provider failure")
        message = self.thread.send.call_args.args[0]
        self.assertIn("worker exit 1", message)
        self.assertIn(Path(diagnostic.name).name, message)
        self.assertNotIn("synthetic private provider failure", str(self.thread.send.call_args_list))

    async def test_worker_launch_failure_closes_private_diagnostic(self):
        with patch.object(asyncio, "create_subprocess_exec", AsyncMock(side_effect=OSError("synthetic"))) as launch:
            await self.client.execute(self.thread, "task")
        self.assertTrue(launch.call_args.kwargs["stderr"].closed)
        self.assertIn("Discord/worker error", self.thread.send.call_args.args[0])

    async def test_cancellation_interrupts_worker_and_denies_approval(self):
        stream = asyncio.StreamReader()
        writes = []
        process = SimpleNamespace(stdout=stream, returncode=None, wait=AsyncMock(return_value=130),
                                  send_signal=lambda sig: writes.append(sig),
                                  stdin=SimpleNamespace(write=writes.append, drain=AsyncMock()))
        with patch.object(asyncio, "create_subprocess_exec", AsyncMock(return_value=process)):
            task = asyncio.create_task(self.client.execute(self.thread, "task"))
            await asyncio.sleep(0.01)
            task.cancel()
            with self.assertRaises(asyncio.CancelledError):
                await task
        self.assertIn(signal.SIGINT, writes)
        self.assertIn(b'{"approve":false}\n', writes)


if __name__ == "__main__":
    unittest.main()
