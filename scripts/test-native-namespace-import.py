#!/usr/bin/env python3
"""Drive Sift's native import review against a disposable loopback broker."""

import argparse
from contextlib import contextmanager
from http.client import HTTPConnection
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import re
import runpy
import subprocess
import threading
from urllib.parse import unquote, urlsplit
import xml.etree.ElementTree as ET


DESKTOP = runpy.run_path(str(Path(__file__).with_name("test-packaged-desktop.py")))
Desktop = DESKTOP["Desktop"]
Atspi = DESKTOP["Atspi"]
wait_for = DESKTOP["wait_for"]
managed_process = DESKTOP["managed_process"]
wait_for_bus_name = DESKTOP["wait_for_bus_name"]

PROFILE = "Northstar Production Fixture"
BROKER = "northstar-local"
TOPIC = "order-events"
SUBSCRIPTION = "notifications"
RULE = "schema-gate"
RULE_PATH = f"/{TOPIC}/subscriptions/{SUBSCRIPTION}/rules"
OVERWRITE_QUEUES = ("orders-hold", "settlement-audit", "receipts-audit")
BEFORE = "Before import"
AFTER = "Reviewed setting"


def entry(name, description):
    return (
        f'<entry xmlns="http://www.w3.org/2005/Atom">'
        f"<title>{name}</title><content>{description}</content></entry>"
    )


@contextmanager
def namespace_fixture(overwrite):
    writes = []
    queues = {
        f"/{name}": entry(
            name, f"<QueueDescription><UserMetadata>{BEFORE}</UserMetadata></QueueDescription>",
        )
        for name in OVERWRITE_QUEUES
    } if overwrite else {}
    revisions = {path: f'"{path[1:]}-before"' for path in queues}
    rule = entry(
        RULE,
        '<RuleDescription xmlns:i="http://www.w3.org/2001/XMLSchema-instance" '
        'xmlns:sb="http://schemas.microsoft.com/netservices/2010/10/servicebus/connect">'
        '<Filter i:type="sb:SqlFilter"><SqlExpression>schemaVersion = 2</SqlExpression>'
        "</Filter></RuleDescription>",
    )
    topic = entry(TOPIC, "<TopicDescription><MaxSizeInMegabytes>1024</MaxSizeInMegabytes></TopicDescription>")
    subscription = entry(SUBSCRIPTION, "<SubscriptionDescription/>")

    class Handler(BaseHTTPRequestHandler):
        def destination(self):
            return unquote(urlsplit(self.path).path)

        def reply(self, status, body="", **headers):
            data = body.encode()
            self.send_response(status)
            self.send_header("Content-Length", str(len(data)))
            for field, content in headers.items():
                self.send_header(field, content)
            self.end_headers()
            self.wfile.write(data)

        def do_GET(self):
            path = self.destination()
            if path == "/$namespaceinfo":
                self.reply(200, entry(BROKER, f"<NamespaceInfo><Name>{BROKER}</Name></NamespaceInfo>"))
            elif path == f"/{TOPIC}":
                self.reply(200, topic, ETag='"topic-one"')
            elif path == f"/{TOPIC}/subscriptions/{SUBSCRIPTION}":
                self.reply(200, subscription)
            elif path == RULE_PATH:
                self.reply(200, f"<feed>{rule}</feed>")
            elif path in {"/$Resources/queues", "/$Resources/topics"}:
                self.reply(200, f"<feed>{''.join(queues.values())}</feed>" if "queues" in path else "<feed/>")
            elif path in queues:
                self.reply(200, queues[path], ETag=revisions[path])
            else:
                self.reply(404)

        def do_PUT(self):
            path = self.destination()
            contents = self.rfile.read(int(self.headers["Content-Length"])).decode()
            writes.append(path)
            if overwrite and self.headers.get("If-Match") != revisions.get(path):
                self.reply(412)
                return
            if path != "/orders-hold":
                self.reply(403)
                return
            queues[path] = contents.replace("<content", "<title>orders-hold</title><content", 1)
            revisions[path] = '"orders-hold-after"'
            self.reply(200 if overwrite else 201, queues[path])

        def do_DELETE(self):
            writes.append(f"DELETE {self.destination()}")
            self.reply(403)

        def log_message(self, *_):
            pass

    with ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            yield server.server_port, writes
        finally:
            server.shutdown()
            thread.join(timeout=5)


def choose_import(ui, path, mode="Create missing only"):
    ui.click("File")
    ui.click(r"Import entities(?: ⏵)?")
    ui.click(re.escape(PROFILE) + r"(?: ⏵)?")
    ui.click(mode)

    def chooser():
        result = subprocess.run(
            ["xdotool", "search", "--onlyvisible", "--name", "Import namespace entities"],
            capture_output=True, text=True, timeout=5,
        )
        return result.stdout.splitlines()[0] if result.returncode == 0 and result.stdout else None

    window = wait_for("the native import file chooser", chooser, seconds=45)
    ui.xdo("windowfocus", "--sync", window)
    # GTK's Home shortcut selects the disposable HOME containing the single
    # input file. Choose the file from the list rather than the location entry.
    ui.xdo("key", "--delay", "200", "alt+Home")

    try:
        # The isolated GTK chooser does not expose its rows on Sift's AT-SPI
        # bus. In the fixture display, the only file is the first list row.
        ui.xdo("mousemove", "--window", window, "385", "84", "click", "--repeat", "2", "1")
        wait_for("the native file chooser to close", lambda: chooser() is None)
    except AssertionError:
        subprocess.run(
            ["import", "-window", window, str(path.parent / "chooser-failure.png")],
            timeout=15, check=False,
        )
        raise
    ui.focus_window()
    ui.expect("Destination read. Nothing has been written.")


def screenshot(ui, path):
    ui.xdo("mousemove_relative", "1", "0")
    subprocess.run(["import", "-window", ui.window, str(path)], timeout=15, check=True)


@contextmanager
def desktop_fixture(binary, log):
    os.environ["AT_SPI_BUS_ADDRESS"] = os.environ["DBUS_SESSION_BUS_ADDRESS"]
    launcher = os.environ.get("SIFT_ATSPI_LAUNCHER", "/usr/lib/at-spi-bus-launcher")
    registry = os.environ.get("SIFT_ATSPI_REGISTRY", "/usr/lib/at-spi2-registryd")
    with (
        managed_process([launcher, "--a11y=1", "--screen-reader=1"], stdout=log, stderr=log),
        managed_process([registry], stdout=log, stderr=log),
    ):
        wait_for_bus_name("org.a11y.atspi.Registry")
        wait_for_bus_name("org.a11y.Bus")
        Atspi.set_timeout(1000, 5000)
        Atspi.init()
        with managed_process([str(binary)], stdout=log, stderr=subprocess.STDOUT) as process:
            ui = Desktop(process)
            try:
                yield ui
            except Exception:
                ui.dump()
                raise


def read_queue(port, name):
    client = HTTPConnection("127.0.0.1", port, timeout=5)
    try:
        client.request("GET", f"/{name}")
        response = client.getresponse()
        assert response.status == 200, response.status
        document = ET.fromstring(response.read())
        return document.findtext(".//{*}UserMetadata"), response.getheader("ETag")
    finally:
        client.close()


def verify_overwrite(ui, path, evidence, port, writes):
    choose_import(ui, path, "Create and overwrite")
    ui.expect(f"Destination: {PROFILE} · {BROKER}")
    for name in OVERWRITE_QUEUES:
        ui.expect(f"Queue · {name} — Update", ui.BUTTON)
    ui.expect("Rule · order-events / notifications / schema-gate — Unchanged", ui.BUTTON)
    ui.click("Queue · orders-hold — Update")
    ui.expect('user_metadata: "Before import" to "Reviewed setting"')
    assert not writes, writes
    assert [read_queue(port, name) for name in OVERWRITE_QUEUES] == [
        (BEFORE, f'"{name}-before"') for name in OVERWRITE_QUEUES
    ]
    ui.enter("Confirm profile name", PROFILE)
    screenshot(ui, evidence / "overwrite-review.png")
    ui.click("Apply 3 changes")
    ui.expect("Partially applied")
    ui.expect("Queue · orders-hold — Updated")
    ui.expect("Queue · settlement-audit — Denied · not applied")
    ui.expect("Queue · receipts-audit — Not attempted")
    ui.expect("Rule · order-events / notifications / schema-gate — Unchanged")
    assert writes == ["/orders-hold", "/settlement-audit"], writes
    assert [read_queue(port, name) for name in OVERWRITE_QUEUES] == [
        (AFTER, '"orders-hold-after"'),
        (BEFORE, '"settlement-audit-before"'),
        (BEFORE, '"receipts-audit-before"'),
    ]
    screenshot(ui, evidence / "overwrite-partial-result.png")
    print(
        "Prod overwrite: strong If-Match update confirmed by broker readback; "
        "second update denied, third not attempted; unchanged rule retained.",
        flush=True,
    )


def run(binary: Path, sandbox: Path, evidence: Path, overwrite: bool):
    path = Path.home() / "northstar-staging.json"
    data = {
        "sift_export_version": 1,
        "queues": [{"name": "orders-hold"}, {"name": "settlement-audit"}],
        "topics": [{"name": TOPIC, "max_size_in_megabytes": 2048}],
        "subscriptions": [{"topic": TOPIC, "name": SUBSCRIPTION}],
        "rules": [{
            "topic": TOPIC, "subscription": SUBSCRIPTION, "name": RULE,
            "filter": {"Sql": {"expression": "schemaVersion = 3"}}, "action": None,
        }],
    }
    if overwrite:
        path = path.with_name("northstar-overwrite.json")
        data["queues"] = [{"name": name, "user_metadata": AFTER} for name in OVERWRITE_QUEUES]
        data["topics"] = []
        data["rules"][0]["filter"]["Sql"]["expression"] = "schemaVersion = 2"
    path.write_text(json.dumps(data))
    desktop_log = sandbox / "desktop.log"
    with namespace_fixture(overwrite) as (port, writes), desktop_log.open("w") as log:
        connection = (
            f"Endpoint=sb://127.0.0.1:1;SharedAccessKeyName=fixture;SharedAccessKey=offline;"
            f"UseDevelopmentEmulator=true;ManagementEndpoint=http://127.0.0.1:{port}/"
        )
        with desktop_fixture(binary, log) as ui:
            ui.focus_window()
            ui.click("Connect…")
            ui.expect(r"Connect to (?:a namespace|Service Bus)")
            ui.enter("Name", PROFILE)
            ui.click("Environment|Unset", (Atspi.Role.COMBO_BOX,))
            ui.click("Prod")
            ui.enter(
                "Endpoint=sb://…;SharedAccessKeyName=…;SharedAccessKey=…",
                connection, Atspi.Role.PASSWORD_TEXT, placeholder=True,
            )
            ui.click("Connect")
            ui.expect(f"Connected: {PROFILE}")

            if overwrite:
                verify_overwrite(ui, path, evidence, port, writes)
                return

            choose_import(ui, path)
            ui.expect(f"Destination: {PROFILE} · {BROKER}")
            ui.expect("Queue · orders-hold — Create", ui.BUTTON)
            ui.expect("Queue · settlement-audit — Create", ui.BUTTON)
            ui.expect("Subscription · order-events / notifications — Unchanged", ui.BUTTON)
            ui.click("Topic · order-events — Skip existing")
            ui.expect("max_size_in_megabytes: 1024 to 2048")
            screenshot(ui, evidence / "review.png")
            ui.click("Create and overwrite")
            ui.expect("Rule · order-events / notifications / schema-gate — Blocked · changed rule", ui.BUTTON)
            ui.enter("Confirm profile name", PROFILE)
            ui.click("Apply 3 changes")
            ui.expect("Resolve blocked rows or choose a different mode before applying.")
            assert not writes, writes
            ui.click("Cancel")
            assert not writes, writes

            choose_import(ui, path)
            ui.click("Apply 2 changes")
            ui.enter("Confirm profile name", "Wrong Production profile")
            ui.click("Apply 2 changes")
            ui.expect("Destination read. Nothing has been written.")
            assert not writes, writes
            ui.click("Confirm profile name", (Atspi.Role.ENTRY,))
            ui.xdo("key", "ctrl+a")
            ui.xdo("type", "--clearmodifiers", "--delay", "0", PROFILE)
            ui.click("Apply 2 changes")
            ui.expect("Partially applied")
            ui.expect("Queue · orders-hold — Created")
            ui.expect("Queue · settlement-audit — Denied · not applied")
            assert writes == ["/orders-hold", "/settlement-audit"], writes
            screenshot(ui, evidence / "partial-result.png")
            ui.click("Start fresh review…")
            ui.expect("Destination read. Nothing has been written.")
            assert writes == ["/orders-hold", "/settlement-audit"], writes


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("binary", type=Path)
    parser.add_argument("sandbox", type=Path)
    parser.add_argument("evidence", type=Path)
    parser.add_argument("--overwrite", action="store_true", help="exercise a safe partial overwrite")
    args = parser.parse_args()
    sandbox = args.sandbox.resolve()
    if (
        not os.environ.get("DISPLAY")
        or not os.environ.get("DBUS_SESSION_BUS_ADDRESS", "").startswith("unix:")
        or Path(os.environ.get("XDG_CONFIG_HOME", "/")).resolve() != sandbox / "config"
        or Path.home().resolve() != sandbox / "home"
    ):
        parser.error("run under an isolated X11 display, D-Bus session and temporary home/config")
    run(args.binary.resolve(), args.sandbox, args.evidence, args.overwrite)
