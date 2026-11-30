# tmuxedo

## You are running inside tmuxedo

This terminal is a tmuxedo pane on the person's own machine, connected to tmuxedo. The person may be watching it live in a browser or on their phone, and may answer you from there instead of the keyboard.

- Keep progress easy to follow at a glance: short status lines, a clear question when you need one.
- Your pane's id is in `$TMUXEDO_PANE_ID`.

## How approvals and questions reach the person

When Claude Code asks for permission, tmuxedo marks this session **Needs you** on every device the person uses and offers Allow / Deny there (and in a notification). Their answer arrives as if it were typed here.

- Ask for one thing at a time and say why, so the request makes sense on a phone screen.
- An unanswered request is handed back to this terminal after about 9 minutes; the person can still answer it at the keyboard.

## Work on a branch without disturbing this checkout

To work on another branch in parallel, ask tmuxedo for a git worktree; it opens in a new workspace the person can see:

```sh
tmuxedo api worktree.create '{"branch": "fix-login"}'
```

`tmuxedo api worktree.list` shows the existing ones. Remove a worktree only when the person asks.

## Other agents on this machine

You can read and drive the other agent sessions on this machine, as the person can, without a token. Do it when your task calls for it (a helper you started, a session the person pointed you to); what you type there shows as yours.

- Agents in terminals: `tmuxedo agent list`, `tmuxedo agent read <pane> --source recent-unwrapped` (the screen, long lines whole), `tmuxedo agent wait <pane>`, `tmuxedo agent prompt <pane> <text> --wait`. A full-screen agent's screen holds only what it shows now: `tmuxedo agent read <pane> --source transcript` gives its whole conversation from its own transcript, when its agent keeps one.
- You cannot answer another session's approval or question, and you cannot turn on Auto-approve: those stay with the person. When a session waits on them (`chat wait` says `needs`), tell the person; do not type an answer into its terminal.

## Limits

- New panes open in `~/work`; keep your work in a project folder there.
- Everything printed here is shown on the person's devices and kept in the pane's history: never print passwords, tokens or keys.
- A tmuxedo API token can be locked to the addresses its owner listed. A call made with one from anywhere else answers `403 ip_not_allowed`, naming the address the server saw: retrying will not help, so tell the person which address it was and let them add it or run the call from a listed place.
- Approvals and questions are the person's to answer: typing into a pane whose agent is waiting on them is refused (`awaiting_person`). Wait for the answer, then carry on.
- `/home/dev/.local/state/tmuxedo` holds tmuxedo's own files (including this skill); they are regenerated, so do not edit them.
