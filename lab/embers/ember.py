#!/usr/bin/env python3
"""An ember is a personal agent with its own identity, described by one file (lab/embers/navi.md).

  ember.py parse <file>   the front matter plus the brief, as JSON
  ember.py render <file>  kagent YAML (AgentTemplate, Agent, RemoteMCPServer) and the registry ConfigMap

Standard library only. The front matter is flat YAML (scalars and [a, b] lists), so OpenTofu can
yamldecode the same block."""
import json, pathlib, re, sys

here = pathlib.Path(__file__).parent
TENANT = "insightfullens.com"
KEYS = {"name", "sponsor", "kind", "listens", "can"}
OPTIONAL = {"sponsor_name"}  # the sponsor's display name ("Mail in Sam's Inbox"); else ms-broker uses the address
MAX_SPONSOR_NAME = 100
LISTENS = {"mail.received", "chat.message"}
# Per kind, the fixed permission menu: a file can only narrow it.
MENUS = {"calendar": ["read_freebusy", "hold_tentative", "draft_reply", "message_sponsor"]}
TOOLS = ["navi_read_request", "navi_free_busy", "navi_hold", "navi_draft_reply", "navi_ask_sponsor"]
TOOLS_URL = "http://tools.agentgateway-system.svc.cluster.local:8080/ember/mcp"
# The tool server's name. Claude Code names its tools mcp__<server>__<tool>, and the ember harness
# (lab/harness-ember/managed-settings.json) allows exactly mcp__ember__<each of TOOLS>: one word,
# so no character of it can be rewritten on the way.
SERVER = "ember"
HARNESS = "claude-ember"  # lab/cluster/claude-ember.yaml: no built-in tools, only the ember tools
REGISTRY_NAMESPACES = ["mail", "events"]  # ms-broker reads it in mail, the event broker in events


class EmberError(Exception):
    pass


def _scalar(v):
    v = v.strip()
    if len(v) >= 2 and v[0] == v[-1] and v[0] in "\"'":
        return v[1:-1]
    return v


def _value(raw):
    raw = raw.strip()
    if raw.startswith("["):
        # a list: comments after the closing bracket are dropped
        end = raw.find("]")
        if end < 0:
            raise EmberError(f"unterminated list: {raw}")
        inner = raw[1:end].strip()
        return [_scalar(x) for x in inner.split(",")] if inner else []
    if raw[:1] in "\"'":
        end = raw.find(raw[0], 1)
        if end < 0:
            raise EmberError(f"unterminated string: {raw}")
        return raw[1:end]
    return re.split(r"\s+#", raw, maxsplit=1)[0].strip()


def ember_files(directory=here):
    """The ember files in a directory: every *.md that starts with a `---` line, but the shared
    preamble (other notes there, such as m365-setup.md, are not embers). lab/tofu/embers.tf
    selects with the same rule."""
    return sorted(p.name for p in pathlib.Path(directory).glob("*.md")
                  if p.name != "preamble.md" and p.read_text().startswith("---\n"))


def parse(path):
    text = pathlib.Path(path).read_text()
    m = re.match(r"---\n(.*?)\n---[ \t]*\n?(.*)\Z", text, re.S)
    if not m:
        raise EmberError("no front matter: the file must start with a --- block")
    front, brief = m.groups()
    fields = {}
    for line in front.splitlines():
        if not line.strip() or line.lstrip().startswith("#"):
            continue
        key, sep, raw = line.partition(":")
        key = key.strip()
        if not sep or not re.fullmatch(r"[a-z_]+", key):
            raise EmberError(f"cannot read front matter line: {line}")
        if key not in KEYS | OPTIONAL:
            raise EmberError(f"unknown key: {key}")
        if key in fields:
            raise EmberError(f"duplicate key: {key}")
        fields[key] = _value(raw)
    for key in sorted(KEYS - fields.keys()):
        raise EmberError(f"missing key: {key}")
    name = fields["name"]
    if not re.fullmatch(r"[A-Za-z][A-Za-z0-9]*", name):
        raise EmberError(f"name must be one word of letters and digits: {name!r}")
    sponsor = fields["sponsor"]
    if not re.fullmatch(r"[^@\s]+@" + re.escape(TENANT), sponsor):
        raise EmberError(f"sponsor must be an @{TENANT} address: {sponsor!r}")
    kind = fields["kind"]
    if kind not in MENUS:
        raise EmberError(f"unknown kind: {kind}")
    for key in ("listens", "can"):
        if not isinstance(fields[key], list):
            raise EmberError(f"{key} must be a list like [a, b]")
    for l in fields["listens"]:
        if l not in LISTENS:
            raise EmberError(f"unknown listen: {l} (known: {', '.join(sorted(LISTENS))})")
    for c in fields["can"]:
        if c not in MENUS[kind]:
            raise EmberError(f"can: {c} is not on the {kind} menu ({', '.join(MENUS[kind])})")
    e = {"name": name, "address": f"{name.lower()}@{TENANT}", "sponsor": sponsor, "kind": kind,
         "listens": fields["listens"], "can": fields["can"], "brief": brief.strip()}
    if "sponsor_name" in fields:
        sn = fields["sponsor_name"]
        if (not isinstance(sn, str) or not sn.strip() or len(sn) > MAX_SPONSOR_NAME
                or any(not c.isprintable() for c in sn)):
            raise EmberError(f"sponsor_name must be a short line of text: {sn!r}")
        e["sponsor_name"] = sn.strip()
    return e


def render(path):
    e = parse(path)
    n = e["name"].lower()
    preamble = (here / "preamble.md").read_text().strip().replace("{name}", e["name"]).replace("{sponsor}", e["sponsor"])
    registry = {k: v for k, v in e.items() if k != "brief"}
    docs = [
        # With actorJwt, Substrate's egress adds the session's signed token on the way out: the
        # broker resolves it to the ember (lab/cluster/embers.yaml keeps it on the route).
        {"apiVersion": "api.kagent.dev/v1alpha3", "kind": "RemoteMCPServer",
         "metadata": {"name": SERVER, "namespace": "kagent"},
         "spec": {"description": "The ember tools (ms-broker), through agentgateway.",
                  "protocol": "STREAMABLE_HTTP", "url": TOOLS_URL,
                  "actorJwt": {"audiences": ["kagent-agent-info"], "expirationSeconds": 900}}},
        {"apiVersion": "api.kagent.dev/v1alpha3", "kind": "AgentTemplate",
         "metadata": {"name": n, "namespace": "kagent"},
         "spec": {"description": f"{e['name']}, {e['sponsor']}'s ember.",
                  "modelConfig": {"name": "claude-coder"},
                  "systemPrompt": preamble + "\n\n" + e["brief"],
                  "tools": [{"mcp": {"server": {"kind": "RemoteMCPServer", "name": SERVER},
                                     "tools": TOOLS}}]}},
        # No built-in tools at all (claude-ember.yaml): the ember tools are all it can use. No
        # egressPolicyRefs: its sandbox reaches nothing but its one tool server, the tools gateway.
        {"apiVersion": "api.kagent.dev/v1alpha3", "kind": "Agent",
         "metadata": {"name": n, "namespace": "kagent", "labels": {"botabot.dev/kind": "ember"}},
         "spec": {"template": {"ref": {"name": n}}, "harnessRef": {"name": HARNESS}}},
    ]
    for ns in REGISTRY_NAMESPACES:
        docs.append({"apiVersion": "v1", "kind": "ConfigMap",
                     "metadata": {"name": f"ember-{n}", "namespace": ns, "labels": {"botabot.dev/ember": "true"}},
                     "data": {"ember.json": json.dumps(registry, indent=2)}})
    return docs


def main(argv):
    if len(argv) != 3 or argv[1] not in ("parse", "render"):
        print("usage: ember.py parse|render <file>", file=sys.stderr)
        return 1
    try:
        if argv[1] == "parse":
            print(json.dumps(parse(argv[2]), indent=2))
        else:
            # JSON is YAML: one document per object, string escapes included.
            print("\n---\n".join(json.dumps(d, indent=2) for d in render(argv[2])))
    except (EmberError, OSError) as err:
        print(f"ember: {err}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
