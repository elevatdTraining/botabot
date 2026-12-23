"""python3 -m unittest discover -s lab/cluster -p 'test_egress.py': egress.py's ingress check."""
import pathlib, sys, tempfile, textwrap, unittest

here = pathlib.Path(__file__).parent
sys.path.insert(0, str(here))
import egress

GOOD = """
apiVersion: networking.k8s.io/v1
kind: NetworkPolicy
metadata: {name: ms-broker-wake, namespace: mail}
spec:
  podSelector: {matchLabels: {app: ms-broker}}
  policyTypes: [Ingress]
  ingress:
    - from:
        - namespaceSelector: {matchLabels: {kubernetes.io/metadata.name: events}}
          podSelector: {matchLabels: {app: event-broker}}
      ports: [{protocol: TCP, port: 8086}]
"""


def callers(*docs):
    with tempfile.TemporaryDirectory() as d:
        for i, text in enumerate(docs):
            (pathlib.Path(d) / f"p{i}.yaml").write_text(textwrap.dedent(text))
        return egress.ingress_callers("mail", "ms-broker", 8086, files=sorted(pathlib.Path(d).glob("*.yaml")))


class IngressTest(unittest.TestCase):
    def test_named_callers(self):
        self.assertEqual(callers(GOOD), {("events", (("app", "event-broker"),))})

    def test_named_port_fails(self):
        with self.assertRaises(AssertionError):
            callers(GOOD.replace("port: 8086", "port: wake"))

    def test_match_expressions_selecting_the_pod_fail(self):
        other = GOOD.replace("name: ms-broker-wake", "name: other").replace(
            "podSelector: {matchLabels: {app: ms-broker}}",
            "podSelector: {matchExpressions: [{key: app, operator: In, values: [ms-broker]}]}")
        with self.assertRaises(AssertionError):
            callers(GOOD, other)

    def test_other_apps_are_not_counted(self):
        other = GOOD.replace("name: ms-broker-wake", "name: other").replace("app: ms-broker", "app: mail-mcp")
        self.assertEqual(callers(GOOD, other), {("events", (("app", "event-broker"),))})

    def test_the_lab_passes(self):
        egress.check(egress.render())


if __name__ == "__main__":
    unittest.main()
