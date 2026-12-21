---
name: agent-collaboration
description: Use agent__discover to find collaborators and scope=recent to recover sessions. Check with agent__inspect. Copy exact IDs into agent__chat with agent for a new session or session for follow-ups. Run independent tasks in parallel. Wait for completion events without polling, then verify and combine results.
pin: true
---

# Agent collaboration

Choose a collaborator by expertise or access. Delegate a bounded task with the goal, necessary context, constraints, expected evidence and deliverable. Keep simple work local when delegation would add no value.

Run independent tasks in separate sessions, including multiple sessions with one agent. Give each a distinct scope and avoid overlapping edits. While waiting, do independent work or wait for the completion event. Do not repeat the delegated work or start another session just to check progress.

| Tool | Agent | Session |
| --- | --- | --- |
| `agent__discover` | `{}` lists available agents | `{"agent":"<agent ID>"}` lists running sessions in this conversation. Add `"scope":"recent"` to include finished, waiting and interrupted sessions in order of latest activity |
| `agent__inspect` | `{"agent":"<agent ID>"}` checks capabilities | `{"session":"<session ID>"}` checks status and recent messages |
| `agent__chat` | `{"agent":"<agent ID>","message":"…"}` starts a new session | `{"session":"<session ID>","message":"…"}` continues the same task |

Wait for discovery before inspecting or contacting an unknown agent. Copy IDs exactly from discovery results or the chat response. Display names and mention references can differ from tool IDs. The runtime selects the route. Never pass both IDs together. Use a new session for unrelated work. For follow-ups, reuse the returned `session` or discover and inspect candidate sessions before choosing one.

Discovery is scoped to this conversation. An empty running list can mean the task is waiting for approval, waiting for input or already finished. Use `scope="recent"` with the agent and inspect a candidate before resuming. Copy the session row's `id` or the chat result's `session`. A background `task_id` is a separate handle.

Use `query` to narrow discovery. For more results pass `next_cursor` as `cursor` with the same filters. Session history starts with the latest page.

Check the returned status and reply before reporting success. A queued message is pending. Send a clarification to a running session only if supported. When the host delivers completion events, wait for the event and avoid polling. Use `agent__inspect` to check progress on request. If a call is interrupted, check the session before retrying to avoid duplicating work.

Wait for all results needed for the answer. Acknowledge pending work if the host requires it. Verify evidence, reconcile conflicting findings and give one combined answer. Report failures or missing evidence explicitly.
