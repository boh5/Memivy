# Changelog

## 0.3.0

- **Local official CLI backend (no API key required)**: Connect Memivy directly to already-installed official CLIs on your Mac — **Codex CLI**, **Antigravity CLI (`agy`)**, **Claude Code**, and **Gemini CLI** — alongside the existing **Online API** option for official, relay, and self-hosted endpoints.
- **Sandboxed per-turn MCP bridge**: Each CLI turn runs in an empty private temporary folder with built-in shell and file tools disabled, communicating exclusively with Memivy's ephemeral loopback MCP bridge to preserve atomic saves, read-before-write checks, draft conflict protection, rename-safe citations, and 1-click Undo.
- **Redesigned Local CLI settings UI**: Compact 2×2 CLI picker with live install and login status badges, copyable sign-in commands, primary model dropdown (auto-syncing available models from Codex's local cache and `agy models`, plus custom model ID input), and per-CLI **Reasoning effort** (`Default / Low / Medium / High`) for Codex, AGY, and Claude Code.
- **Quota & control safeguards**: Switching to a local CLI turns off background auto-organization by default (organize batches anytime with a live **Stop** button and fatal-error circuit breaker), skips non-essential title/follow-up calls, shows real CLI startup and wiki tool progress in discussions, supports turning off the AI assistant cleanly, and terminates active CLI process groups on app exit.

## 0.2.1

- **Tool-name-agnostic global MCP instructions**: The persistent `## Memivy` instruction block installed by the MCP setup prompt no longer hardcodes specific tool names, delegating live tool usage to the MCP server instructions that update automatically with Memivy.
- **Seamless compatibility for existing MCP rules**: `memivy-mcp` server instructions now explicitly note that `wiki_index`, `wiki_search`, and `wiki_read` replace legacy `memory_search`, so assistants with older client instructions switch to the 4-tool interface without requiring immediate reconfiguration.

## 0.2.0

- **Plain local Markdown folder (replaces vector RAG)**: Memories and original captures now live as portable Markdown files in a local folder (default `~/Memivy`), readable and editable anytime in Finder, Obsidian, or any editor, with disposable local full-text search and zero 640 MB local embedding model download.
- **Originals inbox & auto/manual organization**: Every capture, voice note, import, and MCP note is saved immediately as an immutable original. Auto-organization runs on a short coalescing window by default (with 1-click undo) and can be turned off in **Settings → AI & models** to organize in batches on demand.
- **Interactive Library Checkup**: Trigger a checkup from the library or a collection to detect duplicates, contradictions, long pages, and stale notes. Review diffs and evidence in discussion, select which proposals to apply (merges unchecked by default), and undo in one click.
- **External-edit safety & portable ZIP backups**: External Markdown edits are detected automatically with a 3-way conflict modal when you have an open editing draft. Backups export and restore portable ZIP snapshots of your Markdown folder.
- **4-tool local MCP server**: External AI assistants now use `wiki_index`, `wiki_read`, `wiki_search`, and `memory_capture` over local stdio to browse your memory catalog, search, read full pages, and capture new originals.

**Upgrading from 0.1.2–0.1.14**: Memivy keeps your existing `memivy.db` untouched on startup and prompts for a lossless offline migration (zero AI calls) into the new Markdown folder, archiving the original database to `~/Library/Application Support/com.memivy.app/legacy/`. After updating, reconnect Memivy's MCP server and send the updated setup prompt once so connected assistants load the 4-tool interface.

## 0.1.14

- Return specific field-level validation diagnostics when an Agent tool call uses invalid arguments, helping models recover on the next step instead of retrying blindly.
- Increase the single-turn Agent loop limit from 12 to 50 steps (with matching 600-second turn timeout, 8 MiB durable checkpoint cap, and oldest-first read-only wire compaction so long multi-step searches and edits stay within the context budget).

This release keeps database schema 3; no database migration or reconfiguration is needed.

## 0.1.13

- Slimmed Memivy's MCP tool descriptions by removing repeated guidance while keeping capture and search rules intact, reducing context overhead for connected assistants.
- Clarified lexical-only retry guidance so connected assistants more reliably narrow overly strict keyword searches when semantic search is off or unavailable.

After updating, reconnect Memivy's MCP server or refresh cached tool definitions in your AI app to load the slimmer descriptions. No changes to your global instructions or database are needed; the database stays on schema 3.

## 0.1.12

- Connected assistants can save useful project decisions from task requests. Saved memories name the project and feature when known, and keep the supporting words in the source.
- The setup prompt adds a short global instruction. The MCP server now supplies the detailed rules for saving and searching memories.

If you connected Memivy before this version, send the new setup prompt once to replace the old Memivy instructions. After later updates, reconnect and refresh cached tool definitions to load the latest guidance.

## 0.1.11

- Connected assistants save a clear title and organized memory. The original words stay available in the memory’s sources, and search uses the organized content.
- The setup prompt adds global instructions for proactive saving and checks the connection and instructions in a new chat.

`memory_capture` requires `title` and `body` alongside the verbatim `text` source. After updating, reconnect or refresh the tool definitions and send the new setup prompt. The database stays on schema 3.

## 0.1.10

- When you choose **Restart and update**, Memivy waits for active MCP work to finish and closes the affected local sessions before installing and restarting.
- See progress in the main window. If the update stops, Memivy shows the problem and keeps the download so you can retry.

If an older version stays open after you choose **Restart and update**, install 0.1.10 once from the DMG. This release keeps database schema 3.

## 0.1.9

- Search saved memories directly by keyword without a model, including within collections and Trash. Add memories from inside a collection and open list actions from the More menu.
- Compare a retained draft with a newer version before continuing to edit. See when memories move to or return from Trash, and undo the most recent deletion from its notification.
- See consistent send and stop controls in both discussion inputs. When a save finishes after the quick window collapses, open the saved memory from the receipt beside the leaf.
- Copy MCP setup prompts and configuration with immediate feedback. Check the local MCP service separately from the connection in your AI app.
- Retry keyword-index repair in place and recover the voice settings form after a configuration read error.

This release keeps database schema 3.

## 0.1.8

- Improve MCP guidance so connected assistants can proactively save useful new or changed facts, preferences, constraints, ideas and decisions without repeated save requests.
- Guide assistants to preserve original wording and undecided status, avoid repeated writes and respect requests not to save.
- Clarify the calling application, source project and optional original conversation address recorded with a memory.
- Update Rustls to 0.23.46 for TLS 1.3 security fixes.

This release keeps database schema 3; no new database migration is required. After updating, reconnect Memivy's MCP server or refresh cached tool definitions to receive the new guidance.

## 0.1.7

- Copy selected memories for AI from the library, a collection or an individual memory. Review and edit the preview, optionally organize it with your configured model, and copy it with source references.
- Remove query parameters, fragments and obviously local addresses from exported web-source metadata while preserving the original saved material.
- Import UTF-8 Markdown and text files with previews, exact-duplicate detection and a reversible batch receipt. Organize imported memories with AI only when you choose to.
- Keep imported filenames and unknown authorship visible in source references. Import time does not stand for writing time, event time or your agreement with the material.
- Apply security patches for DOMPurify, Vite and Undici.

This release upgrades database schema 2 to schema 3, with a private backup before migration. Older app versions cannot open the upgraded library; returning to an older version requires a compatible backup.

## 0.1.6

- Improve the desktop leaf: drag it to move, click to open the quick window, and use its native menu. Restore its saved position when reopening Memivy.
- Check for updates and download them automatically in the background. Choose when to restart and install, or turn automatic updates off in General settings.
- Keep update-setting warnings visible after manual checks and downloads until the setting is saved successfully.
- Apply security patches for DOMPurify 3.4.16 and source-map-js 1.2.2.

This release keeps database schema 2; no new database migration is required.

## 0.1.5

- Discuss topics with the Agent: find, read, create and edit collections, and add, remove or move explicitly selected memories between them.
- Review and undo collection changes alongside memory edits. Repeating an already-saved collection name or description now succeeds safely.
- Let the Agent retrieve relevant memories when needed, with multiple search queries, optional collection scope, and evidence-based memory edits and merges.
- Keep collection membership under your control: choosing a topic focuses the discussion without automatically filing memories or excluding relevant global information.
- Improve the update panel and release packaging, and upgrade the development toolchain to TypeScript 7.
- Upgrade schema 1 libraries directly to schema 2, with a private backup before migration. Preserve memories, original inputs, version history, drafts and existing collection memberships. Returning to an older app requires a compatible backup.
- MCP integration change: `memory_search` now accepts a `queries` array of objects with `text` and `keywords` instead of a single `query`. Clients that cache tool definitions should refresh them.

## 0.1.4

- Version-only release for verifying in-app updates from 0.1.3.
- Update through Settings → App updates; application features and database schema are unchanged.

## 0.1.3

- Check for updates in Settings, download a signed update, and confirm installation and restart.
- Preserve drafts before installation and defer updates while background work, recording, or MCP connections are active.
- Add migration backups and transactional database upgrades for future schema changes; this release keeps schema 1.

Users on 0.1.2 or earlier must install this version manually once to enable future in-app updates. Apple Silicon and macOS 26 or later only; ad-hoc signed and not notarized.

## 0.1.2

First public release.

- Save and edit notes on your Mac, with original text, earlier versions and undo for AI changes.
- Ask AI about your saved memories and continue the conversation.
- Capture ideas in the desktop quick window, use voice input and optionally search by meaning.
- Organize memories with pins and collections; back up and restore your library.
- Connect AI tools that support MCP to save and search memories.
- Chinese and English interfaces.

Apple Silicon and macOS 26 or later only. Ad-hoc signed; not notarized by Apple.
No automatic updater. See [installation and upgrade instructions (Chinese)](https://github.com/boh5/memivy/blob/main/README.zh-CN.md#开始使用).

## 0.1.1

Unpublished draft. Superseded by 0.1.2 after fixing main-application startup.

## 0.1.0

Unpublished release attempt. Superseded after fixing release-package verification.
