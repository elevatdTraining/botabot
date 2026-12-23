import json, pathlib, sys, tempfile, unittest

here = pathlib.Path(__file__).parent
sys.path.insert(0, str(here))
import ember
NAVI = str(here / "navi.md")


def write(text):
    f = tempfile.NamedTemporaryFile("w", suffix=".md", delete=False)
    f.write(text)
    f.close()
    return f.name


GOOD = """---
name: Navi
sponsor: sam@insightfullens.com
kind: calendar
listens: [mail.received]
can: [read_freebusy]
---
Be brief.
"""


class EmberTest(unittest.TestCase):
    def test_parses_navi(self):
        e = ember.parse(NAVI)
        self.assertEqual(e["address"], "navi@insightfullens.com")
        self.assertEqual(e["can"], ["read_freebusy", "hold_tentative", "draft_reply", "message_sponsor"])
        self.assertEqual(sorted(e), ["address", "brief", "can", "kind", "listens", "name", "sponsor", "sponsor_name"])
        self.assertEqual(e["sponsor_name"], "Sam")

    def test_sponsor_name_is_optional_and_checked(self):
        self.assertNotIn("sponsor_name", ember.parse(write(GOOD)))
        for bad in ['""', "[a, b]", "x" * 101, '"Sam\tX"']:
            with self.assertRaises(ember.EmberError, msg=bad):
                ember.parse(write(GOOD.replace("kind:", f"sponsor_name: {bad}\nkind:")))

    def test_can_outside_menu_fails(self):
        with self.assertRaisesRegex(ember.EmberError, "send_mail"):
            ember.parse(write(GOOD.replace("[read_freebusy]", "[send_mail]")))

    def test_unknown_key_fails(self):
        with self.assertRaisesRegex(ember.EmberError, "colour"):
            ember.parse(write(GOOD.replace("kind:", "colour: red\nkind:")))

    def test_unknown_listen_fails(self):
        with self.assertRaisesRegex(ember.EmberError, "file.created"):
            ember.parse(write(GOOD.replace("[mail.received]", "[file.created]")))

    def test_sponsor_must_be_in_tenant(self):
        with self.assertRaises(ember.EmberError):
            ember.parse(write(GOOD.replace("sam@insightfullens.com", "sam@example.com")))

    def test_name_is_one_word(self):
        with self.assertRaises(ember.EmberError):
            ember.parse(write(GOOD.replace("name: Navi", 'name: "Navi Two"')))

    def test_render_agent_has_no_tools_but_ember(self):
        docs = ember.render(NAVI)
        template = next(d for d in docs if d["kind"] == "AgentTemplate")
        self.assertEqual(len(template["spec"]["tools"]), 1)
        mcp = template["spec"]["tools"][0]["mcp"]
        self.assertEqual(mcp["server"]["name"], "ember")
        self.assertEqual(mcp["tools"], ["navi_read_request", "navi_free_busy", "navi_hold",
                                        "navi_draft_reply", "navi_ask_sponsor"])
        agent = next(d for d in docs if d["kind"] == "Agent")
        self.assertEqual((agent["metadata"]["namespace"], agent["metadata"]["name"]), ("kagent", "navi"))
        server = next(d for d in docs if d["kind"] == "RemoteMCPServer")
        self.assertEqual(server["metadata"]["name"], "ember")
        self.assertEqual(server["spec"]["url"], "http://tools.agentgateway-system.svc.cluster.local:8080/ember/mcp")
        # The broker knows the session only by its actor token.
        self.assertEqual(server["spec"]["actorJwt"]["audiences"], ["kagent-agent-info"])

    def test_render_agent_runs_on_ember_harness_without_egress(self):
        agent = next(d for d in ember.render(NAVI) if d["kind"] == "Agent")
        self.assertEqual(agent["spec"]["harnessRef"], {"name": "claude-ember"})
        self.assertNotIn("egressPolicyRefs", agent["spec"])
        self.assertEqual(sorted(agent["spec"]), ["harnessRef", "template"])

    def test_ember_harness_allows_exactly_the_tools(self):
        settings = json.loads((here / ".." / "harness-ember" / "managed-settings.json").read_text())
        self.assertEqual(sorted(settings["permissions"]["allow"]),
                         sorted(f"mcp__{ember.SERVER}__{t}" for t in ember.TOOLS))
        self.assertEqual(settings["permissions"]["defaultMode"], "dontAsk")
        self.assertTrue(settings["allowManagedPermissionRulesOnly"])
        self.assertEqual(sorted(s["serverName"] for s in settings["allowedMcpServers"]),
                         sorted([ember.SERVER, "kagent_hitl"]))
        # The mail harness gains none of them.
        mail = json.loads((here / ".." / "harness-noshell" / "managed-settings.json").read_text())
        self.assertFalse(any(a.startswith(f"mcp__{ember.SERVER}__") for a in mail["permissions"]["allow"]))
        self.assertFalse(any(a.startswith("mcp__mail__") for a in settings["permissions"]["allow"]))
        # Same built-in deny list as the mail harness.
        self.assertEqual(settings["permissions"]["deny"], mail["permissions"]["deny"])

    def test_gateway_allows_exactly_the_tools(self):
        text = (here / ".." / "cluster" / "embers.yaml").read_text()
        import re
        self.assertEqual(sorted(re.findall(r"mcp\.tool\.name == \"(\w+)\"", text)), sorted(ember.TOOLS))

    def test_brief_after_preamble(self):
        docs = ember.render(NAVI)
        template = next(d for d in docs if d["kind"] == "AgentTemplate")
        prompt = template["spec"]["systemPrompt"]
        preamble = (here / "preamble.md").read_text().replace("{name}", "Navi").replace("{sponsor}", "sam@insightfullens.com")
        self.assertTrue(prompt.startswith(preamble))
        self.assertTrue(prompt.endswith("Holds are 30 minutes unless asked."))

    def test_render_configmap_in_mail_and_events(self):
        cms = [d for d in ember.render(NAVI) if d["kind"] == "ConfigMap"]
        self.assertEqual(sorted(c["metadata"]["namespace"] for c in cms), ["events", "mail"])
        self.assertEqual(cms[0]["data"], cms[1]["data"])
        for c in cms:
            self.assertEqual(c["metadata"]["name"], "ember-navi")
            self.assertEqual(c["metadata"]["labels"], {"botabot.dev/ember": "true"})
            self.assertNotIn("brief", json.loads(c["data"]["ember.json"]))
            self.assertEqual(json.loads(c["data"]["ember.json"])["sponsor_name"], "Sam")

    def test_ember_files_are_the_ones_with_front_matter(self):
        files = ember.ember_files(here)
        self.assertIn("navi.md", files)
        self.assertNotIn("m365-setup.md", files)
        self.assertNotIn("preamble.md", files)
        for f in files:
            ember.parse(here / f)


if __name__ == "__main__":
    unittest.main()
