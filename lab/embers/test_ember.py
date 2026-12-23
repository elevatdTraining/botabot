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
        self.assertEqual(mcp["server"]["name"], "ember-tools")
        self.assertEqual(mcp["tools"], ["navi_read_request", "navi_free_busy", "navi_hold",
                                        "navi_draft_reply", "navi_ask_sponsor"])
        agent = next(d for d in docs if d["kind"] == "Agent")
        self.assertEqual((agent["metadata"]["namespace"], agent["metadata"]["name"]), ("kagent", "navi"))
        server = next(d for d in docs if d["kind"] == "RemoteMCPServer")
        self.assertTrue(server["spec"]["url"].endswith("/ember/mcp"))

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


if __name__ == "__main__":
    unittest.main()
