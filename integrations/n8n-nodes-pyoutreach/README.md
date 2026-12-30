# PyOutreach for n8n

Two nodes for workflows in [n8n](https://n8n.io):

- **PyOutreach** answers conversations (text, buttons, files, templates),
  assigns, closes or hands them over, tells what a customer did, and asks
  registered agents.
- **PyOutreach Trigger** starts a workflow when a message was received,
  delivered, read, clicked or failed, when somebody opted out, or when a
  conversation was handed to sales.

The trigger asks PyOutreach every so often and keeps its place, so nothing is
lost while either side is down. A step that is retried sends no message twice.
PyOutreach checks consent, limits and quiet hours as always.

## Set up

The package is not on npm yet. Install it from a copy of this repository:

```bash
cd ~/.n8n/nodes && npm install /path/to/PyOutreach/integrations/n8n-nodes-pyoutreach
```

Then add a **PyOutreach API** credential with the server's address and an API
key. Give the key `engagement.read`, and `engagement.execute` if the workflow
sends.

## What is tested

Last checked 2026-12-30.

| Area | Tested | How | Not tested |
|---|---|---|---|
| Every operation of the action node | Well | Automated, against a stand-in server, with n8n's own `n8n-workflow` library | Against a running PyOutreach |
| Same key on a retry, errors as PyOutreach words them | Well | Automated | |
| Trigger: first start, going on, a failed call | Well | Automated | More than one page after a long outage |
| Installed in a running n8n | No | | Look and behaviour in its editor |
