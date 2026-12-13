#!/usr/bin/env python3
"""Drive the real Sift release binary on a private Linux desktop."""

from contextlib import contextmanager
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import time
from urllib.error import HTTPError
from urllib.parse import urlsplit
from urllib.request import ProxyHandler, build_opener
import uuid
import xml.etree.ElementTree as ET

import gi

from release_archive import verify_and_unpack

gi.require_version("Atspi", "2.0")
from gi.repository import Atspi, GLib


def wait_for(description, probe, seconds=25):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        result = probe()
        if result:
            return result
        # Wait for externally observable state, not a fixed inter-key delay.
        time.sleep(0.15)
    raise AssertionError(f"timed out waiting for {description}")


@contextmanager
def managed_process(args, **kwargs):
    with subprocess.Popen(args, **kwargs) as process:
        try:
            yield process
        finally:
            if process.poll() is None:
                process.terminate()
                try:
                    process.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait(timeout=5)


def wait_for_bus_name(name):
    subprocess.run(
        ["gdbus", "wait", "--session", "--timeout", "10", name], timeout=15, check=True,
    )


class Desktop:
    # Selectable labels are toggle buttons. Collapsing headers (Queues) are
    # ordinary buttons, sometimes with the current count appended.
    BUTTON = (Atspi.Role.PUSH_BUTTON, Atspi.Role.TOGGLE_BUTTON)
    LABEL = (Atspi.Role.LABEL, Atspi.Role.HEADING, Atspi.Role.STATIC)

    def __init__(self, process):
        self.process = process

    def nodes(self):
        if self.process.poll() is not None:
            raise AssertionError(f"Sift exited unexpectedly ({self.process.returncode})")
        try:
            desktop = Atspi.get_desktop(0)
            for index in range(desktop.get_child_count()):
                app = desktop.get_child_at_index(index)
                if app is None or app.get_process_id() != self.process.pid:
                    continue
                nodes = [app]
                for node in nodes:
                    nodes.extend(
                        child for i in range(node.get_child_count())
                        if (child := node.get_child_at_index(i)) is not None
                    )
                return nodes
        except GLib.Error:
            # The app may be rebuilding the immediate-mode accessibility tree.
            pass
        return []

    @staticmethod
    def xdo(*args, **kwargs):
        return subprocess.run(["xdotool", *args], timeout=8, check=True, **kwargs)

    def focus_window(self):
        def window():
            result = subprocess.run(
                ["xdotool", "search", "--onlyvisible", "--pid", str(self.process.pid),
                 "--name", "^sift$"],
                capture_output=True, text=True, timeout=5,
            )
            return result.stdout.strip() if result.returncode == 0 else None

        self.window = wait_for("the packaged Sift X11 window", window)
        self.xdo("windowfocus", self.window)

    def find(self, pattern, roles, *, placeholder=False):
        matches = []
        for node in self.nodes():
            try:
                if node.get_role() not in roles:
                    continue
                if placeholder:
                    name = node.get_attributes().get("placeholder-text", "")
                else:
                    # Sift prefixes some captions with a private-use icon glyph.
                    name = re.sub(r"^[\ue000-\uf8ff]\s*", "", node.get_name())
                if re.fullmatch(pattern, name):
                    matches.append(node)
            except GLib.Error:
                continue
        if len(matches) > 1:
            raise AssertionError(f"ambiguous accessible control {pattern!r} ({len(matches)} matches)")
        return matches[0] if matches else None

    def expect(self, pattern, roles=LABEL, *, placeholder=False):
        return wait_for(
            f"Sift accessibility node {pattern!r}",
            lambda: self.find(pattern, roles, placeholder=placeholder),
        )

    def expect_payload_text(self, expected):
        def find_text():
            for node in self.nodes():
                try:
                    # The highlighted preview is a read-only text entry.
                    if (node.get_role() == Atspi.Role.ENTRY
                            and Atspi.Text.get_text(node, 0, -1) == expected):
                        return node
                except GLib.Error:
                    continue
            return None

        return wait_for(f"Sift payload text {expected!r}", find_text)

    def click(self, pattern, roles=BUTTON, *, button=1, placeholder=False):
        def bounds():
            node = self.find(pattern, roles, placeholder=placeholder)
            if node is None:
                return None
            try:
                rect = node.get_extents(Atspi.CoordType.SCREEN)
                if rect.width > 0 and rect.height > 0:
                    return node, rect
            except GLib.Error:
                pass
            return None

        node, rect = wait_for(f"on-screen Sift control {pattern!r}", bounds)
        # AT-SPI identifies the control; actual X11 input activates it,
        # including right-click menus and the selectable cells in egui's grid.
        self.xdo("mousemove", str(rect.x + rect.width // 2), str(rect.y + rect.height // 2),
                 "click", str(button))
        return node

    def enter(self, pattern, value, role=Atspi.Role.ENTRY, *, placeholder=False):
        node = self.click(pattern, (role,), placeholder=placeholder)
        self.xdo("type", "--clearmodifiers", "--delay", "0", "--file", "-", input=value, text=True)
        if role != Atspi.Role.PASSWORD_TEXT:
            wait_for(
                f"the entered value for {pattern!r}",
                lambda: Atspi.Text.get_text(node, 0, -1) == value,
            )

    def dump(self):
        print("Last Sift AT-SPI tree (role: name):", file=sys.stderr)
        if self.process.poll() is not None:
            return
        for node in self.nodes():
            try:
                if node.get_role() not in (Atspi.Role.ENTRY, Atspi.Role.PASSWORD_TEXT):
                    print(f"  {node.get_role_name()}: {node.get_name()}", file=sys.stderr)
            except GLib.Error:
                continue


class Broker:
    def __init__(self):
        self.base = os.environ["SIFT_TEST_FLOCI_MANAGEMENT_URL"]
        self.connection = os.environ["SIFT_TEST_FLOCI_CONNECTION_STRING"]
        endpoint = urlsplit(self.base)
        amqp = urlsplit(self.connection.split(";", 1)[0].removeprefix("Endpoint="))
        if ((endpoint.scheme, endpoint.hostname, endpoint.path)
                != ("http", "127.0.0.1", "/devstoreaccount1-servicebus/")
                or (amqp.scheme, amqp.hostname) != ("sb", "127.0.0.1")
                or f";ManagementEndpoint={self.base}" not in self.connection
                or ";UseDevelopmentEmulator=true;" not in self.connection):
            raise ValueError("the desktop workflow requires the private loopback Floci fixture")
        self.client = build_opener(ProxyHandler({}))

    def missing(self, name):
        try:
            with self.client.open(self.base + name, timeout=5):
                raise AssertionError(f"scratch queue already exists: {name}")
        except HTTPError as error:
            with error:
                if error.code != 404:
                    raise

    def expect_count(self, name, expected):
        # Read-only, independent of Sift and its backend. Floci's Atom endpoint
        # reads Artemis's live queue counts, including in-flight deliveries.
        actual = None

        def matches():
            nonlocal actual
            with self.client.open(self.base + name, timeout=5) as response:
                queue = ET.fromstring(response.read())
            title = queue.findtext("./{*}title")
            if title != name:
                raise AssertionError(f"broker returned queue {title!r}, expected {name!r}")
            actual = queue.findtext(".//{*}QueueDescription/{*}MessageCount")
            return actual == str(expected)

        try:
            wait_for(f"broker count {expected} on {name}", matches, seconds=12)
        except AssertionError as error:
            raise AssertionError(f"{error}; last MessageCount={actual!r}") from error
        print(f"Broker reports {expected} message(s) on {name}.", flush=True)


QUEUES = r"Queues(?: \(\d+\))?"
PROFILE = "Packaged Floci"
CONNECT = r"Connect…"


def connect(ui, connection=None):
    if connection is None:
        # Welcome reports the untouched saved profile before the editor adds
        # a second copy of the same credential status.
        ui.expect("Credential not checked")
    ui.click(CONNECT)
    ui.expect("Connect to Service Bus")
    if connection is not None:
        ui.enter("Name", PROFILE)
        ui.enter("Endpoint=sb://…;SharedAccessKeyName=…;SharedAccessKey=…",
                 connection, Atspi.Role.PASSWORD_TEXT, placeholder=True)
    else:
        profile = ui.expect("Name", (Atspi.Role.ENTRY,))
        if Atspi.Text.get_text(profile, 0, -1) != PROFILE:
            raise AssertionError("Sift did not load the saved profile")
        ui.expect("Leave blank to try the saved credential",
                  (Atspi.Role.PASSWORD_TEXT,), placeholder=True)
    ui.click("Connect")
    ui.expect(f"Connected: {PROFILE}")
    ui.expect(r"secrets: Secret Service · v.+")


def create_queue(ui, queue):
    ui.click(QUEUES, button=3)
    ui.click("Create queue…")
    ui.expect("Create queue")
    ui.enter("Name", queue)
    ui.click("Create")


def seed_payload_triage(ui, queue, broker):
    for count, (version, sku, warehouse) in enumerate([
        ("before", "SKU-1182", "Reno"),
        ("after", "SKU-2304", "Boise"),
    ], start=1):
        body = json.dumps({"order": {
            "id": "WR-1042",
            "items": [{"sku": sku, "unit.price": 12.5}, {"sku": "SKU-7701"}],
            "status": "queued",
        }})
        dialog = f"Send to queue '{queue}'"
        ui.click("Send…")
        ui.expect(dialog)
        ui.enter("message body", body, placeholder=True)
        ui.enter("auto", f"order-{version}", placeholder=True)
        ui.enter("e.g. application/json", "application/json", placeholder=True)
        ui.click("Add property")
        ui.enter("key", "warehouse", placeholder=True)
        ui.enter("value", warehouse, placeholder=True)
        ui.click("Send")
        wait_for("the send dialog to close", lambda: ui.find(dialog, ui.LABEL) is None)
        broker.expect_count(queue, count)


def payload_triage(ui, capture=lambda _name: None):
    ui.click("Peek from front")
    ui.click("order-before", ui.LABEL)
    ui.xdo("keydown", "Control_L")
    try:
        ui.click("order-after", ui.LABEL)
    finally:
        ui.xdo("keyup", "Control_L")
    ui.expect("2 selected · 0 hidden")
    ui.click("order-before", ui.LABEL, button=3)
    ui.expect("Copy sequence numbers", ui.BUTTON)
    ui.expect("Export JSONL…", ui.BUTTON)
    ui.xdo("key", "Escape")
    wait_for("the row menu to close", lambda: ui.find("Export JSONL…", ui.BUTTON) is None)
    ui.expect("2 selected · 0 hidden")
    ui.xdo("key", "Menu")
    ui.expect("Export CSV…", ui.BUTTON)
    ui.xdo("key", "Escape")
    wait_for("the keyboard menu to close", lambda: ui.find("Export CSV…", ui.BUTTON) is None)
    ui.click("order-before", ui.LABEL)
    ui.expect("1 selected · 0 hidden")
    ui.click("Tree")
    ui.click("Expand all")
    ui.click(r'"unit\.price": 12\.5')
    ui.expect(re.escape('$.order.items[0]["unit.price"]'))
    capture("tree")

    ui.click("Copy JSONPath")
    entry = ui.click("Find in body", (Atspi.Role.ENTRY,), placeholder=True)
    ui.xdo("key", "ctrl+v")
    wait_for("pasting the copied JSONPath", lambda: Atspi.Text.get_text(entry, 0, -1)
             == '$.order.items[0]["unit.price"]')
    ui.xdo("key", "ctrl+a", "BackSpace")

    ui.click("Collapse all")
    ui.enter("Find in body", "SKU-", placeholder=True)
    ui.expect("1 / 2")
    ui.click("Next match")
    ui.expect("2 / 2")
    capture("find")
    ui.click("Prev match")
    ui.expect("1 / 2")

    ui.click("Pin for compare")
    ui.expect("Select another message to compare with the pin\\.")
    ui.click("order-after", ui.LABEL)
    ui.expect("Metadata changes")
    ui.expect(r'−\s+"sku": "SKU-1182",?')
    ui.expect(r'\+\s+"sku": "SKU-2304",?')
    ui.expect("Custom · warehouse")
    capture("compare")
    ui.click("Unpin")
    ui.expect("Pin for compare", ui.BUTTON)


def expect_body(ui, body):
    ui.click("Copy full text")
    entry = ui.click("Find in body", (Atspi.Role.ENTRY,), placeholder=True)
    ui.xdo("key", "ctrl+v")
    wait_for("the copied message body", lambda: Atspi.Text.get_text(entry, 0, -1) == body)
    ui.xdo("key", "ctrl+a", "BackSpace")


def workflow(binary, sandbox, broker, log):
    unique = uuid.uuid4().hex[:12]
    queue = f"sift-desktop-{unique}"
    row = rf"{queue} \(\d+, \d+, \d+\)"
    message_id = f"msg-{unique}"
    body = f"packaged desktop payload {unique}"
    broker.missing(queue)

    @contextmanager
    def launch():
        with managed_process([str(binary)], stdout=log, stderr=log, cwd=sandbox) as process:
            ui = Desktop(process)
            try:
                ui.focus_window()
                ui.expect("Disconnected")
                ui.click("View")
                ui.click("Log panel", (Atspi.Role.CHECK_BOX,))
                yield ui
            except Exception:
                ui.dump()
                raise

    with launch() as ui:
        print("Connect, browse and create the scratch queue.", flush=True)
        connect(ui, broker.connection)
        ui.click(QUEUES)
        ui.expect("no queues")
        create_queue(ui, queue)
        ui.click(row)
        broker.expect_count(queue, 0)

        print("Send a recognizable payload and exercise a duplicate create.", flush=True)
        ui.click("Send…")
        ui.expect(f"Send to queue '{queue}'")
        ui.enter("message body", body, placeholder=True)
        ui.enter("auto", message_id, placeholder=True)
        ui.click("Send")
        ui.expect(f"Sent 1 message\\(s\\) to '{queue}'")
        broker.expect_count(queue, 1)

        create_queue(ui, queue)
        ui.expect("conflict: the entity already exists or a conflicting operation is in progress")
        ui.expect(f"Connected: {PROFILE}")
        broker.expect_count(queue, 1)
        print("Duplicate create rejected; the connected queue and message survived.", flush=True)

        # Close the folder before restart so opening it after reconnect is
        # independent of whether this build persists egui expansion state.
        ui.click(QUEUES)
        wait_for("Queues folder to close", lambda: not ui.find(row, ui.BUTTON))
        ui.click("File")
        ui.click("Exit")
        if ui.process.wait(timeout=15) != 0:
            raise AssertionError("Sift did not exit cleanly from the File menu")

    config = (sandbox / "config" / "config.toml").read_text()
    if PROFILE not in config or "SharedAccessKey=" in config or broker.connection in config:
        raise AssertionError("saved profile is missing or its connection string was written to config")

    with launch() as ui:
        print("Reopen the desktop and use the saved dummy profile.", flush=True)
        connect(ui)
        ui.click(QUEUES)
        ui.click(row)
        ui.expect(queue)
        print("Restarted and reconnected with the saved profile via the private Secret Service.", flush=True)
        if os.environ.get("SIFT_DESKTOP_SCREENSHOT"):
            # No connection dialog or log pane is open here. Only retain this
            # screenshot if the entire scenario succeeds.
            subprocess.run(
                ["import", "-window", ui.window, str(sandbox / "screenshot.png")],
                timeout=10, check=True,
            )

        print("Peek, receive with lock, then complete the selected message.", flush=True)
        ui.click("Messages")
        ui.click("Peek from front")
        ui.click(message_id, ui.LABEL)
        ui.expect_payload_text(body)
        expect_body(ui, body)
        broker.expect_count(queue, 1)

        ui.click("Receive with lock")
        ui.expect(r"Locked(?: · \d+s)?")
        ui.click(message_id, ui.LABEL)
        ui.expect_payload_text(body)
        expect_body(ui, body)
        ui.expect("Lock token")
        broker.expect_count(queue, 1)

        ui.click("Complete")
        ui.expect(
            "Complete: 0 confirmed · 1 submitted \\(unconfirmed\\) · 0 expired · "
            "0 not attempted · 0 unknown",
            ui.BUTTON,
        )
        broker.expect_count(queue, 0)
        ui.click("Peek from front")
        ui.expect("No messages loaded — use Peek\\.")
        print("Sift submitted completion; Artemis confirmed the queue is empty.", flush=True)

        print("Browse, search, and compare structured messages.", flush=True)
        ui.click("Overview")
        seed_payload_triage(ui, queue, broker)
        ui.click("Messages")
        payload_triage(ui)


def main():
    sandbox = Path(os.environ["SIFT_DESKTOP_SANDBOX"])
    broker = Broker()
    binary, manifest = verify_and_unpack(Path(sys.argv[1]), sandbox)
    print(f"Testing packaged Sift {manifest['version']} ({manifest['git_revision']}).", flush=True)
    # Start the registry on our private bus instead of autostarting the
    # distro's systemd user service, which belongs to the operator's session.
    os.environ["AT_SPI_BUS_ADDRESS"] = os.environ["DBUS_SESSION_BUS_ADDRESS"]
    with (sandbox / "desktop.log").open("w+") as log:
        try:
            with (
                managed_process(
                    [os.environ["SIFT_ATSPI_LAUNCHER"], "--a11y=1", "--screen-reader=1"],
                    stdout=log, stderr=log,
                ),
                managed_process([os.environ["SIFT_ATSPI_REGISTRY"]], stdout=log, stderr=log),
                managed_process(
                    ["gnome-keyring-daemon", "--foreground", "--components=secrets", "--unlock"],
                    stdin=subprocess.PIPE, stdout=log, stderr=log,
                ) as keyring,
            ):
                keyring.stdin.write(b"sift-disposable-keyring\n")
                keyring.stdin.close()
                wait_for_bus_name("org.freedesktop.secrets")
                wait_for_bus_name("org.a11y.atspi.Registry")
                wait_for_bus_name("org.a11y.Bus")
                if keyring.poll() is not None:
                    raise AssertionError("the private Secret Service process exited")
                # The current AccessKit waits for this property, which newer
                # distros have removed from the AT-SPI bus launcher.
                status = subprocess.run(
                    ["gdbus", "call", "--session", "--dest", "org.a11y.Bus",
                     "--object-path", "/org/a11y/bus", "--method",
                     "org.freedesktop.DBus.Properties.Get", "org.a11y.Status",
                     "ScreenReaderEnabled"],
                    timeout=10, capture_output=True, text=True,
                )
                if status.returncode or "true" not in status.stdout:
                    raise AssertionError("the AT-SPI launcher must expose ScreenReaderEnabled; "
                                         "see docs/local-testing.md for SIFT_ATSPI_LAUNCHER")
                Atspi.set_timeout(1000, 5000)
                Atspi.init()
                workflow(binary, sandbox, broker, log)
        except Exception:
            log.seek(0)
            print(log.read(), file=sys.stderr)
            raise


if __name__ == "__main__":
    main()
