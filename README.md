![Memivy: Capture a thought. Pick up the conversation.](docs/media/en/memivy.gif)

<p align="center">
  <strong>English</strong> · <a href="README.zh-CN.md">简体中文</a>
</p>

<p align="center">
  <a href="https://github.com/boh5/memivy/releases/latest">Download Memivy</a> ·
  <a href="#get-started">Get started</a> ·
  <a href="docs/media/en/memivy.mp4">Watch video</a>
</p>

# Memivy, your personal AI memory assistant

**Capture a thought. Pick up the conversation.**

Press a shortcut and speak or type. Memivy captures your ideas and helps refine memories as you use them. When you want to revisit something, just ask—or pick up where you left off.

## Features

- **Start with a shortcut**: Speak or type whenever you have an idea to remember.
- **Pick up where you left off**: Memivy draws on your past memories as you talk, remembering new ideas and changes in your thinking.
- **Plain local Markdown folder**: Your memories and original notes live as standard Markdown files on your Mac (default `~/Memivy`), readable anytime in Finder, Obsidian, or any editor, with no account required.
- **Automatic or manual organization**: New notes are saved instantly to **Originals** and organized automatically by default—or turn auto-organize off and batch-organize whenever you like, plus run **Library checkup** to review duplicates and conflicts.
- **Choose your own model (BYOM)**: Connect your preferred AI model service and keep the same memory folder when you switch models.
- **Let other AI assistants use your memories**: Through local MCP (4 memory tools), other AI assistants can browse your index, search, read memories, and save new originals.

## Get started

You need **an Apple Silicon (M-series) Mac running macOS 26 or later**.

### 1. Install

1. Download the latest DMG from [Releases](https://github.com/boh5/memivy/releases/latest).
2. Open the DMG and drag Memivy into Applications.
3. Eject the disk image, then open Memivy from Applications.

Memivy has not been notarized by Apple. If macOS says it cannot verify the developer or check the app for malicious software, open **System Settings → Privacy & Security**, find the message about Memivy, and click **Open Anyway**. Confirm when prompted. See [Apple's instructions](https://support.apple.com/102445) for the system prompts.

<details>
<summary>Verify the download (optional)</summary>

Download the DMG's matching `.sha256` file and put both files in the same folder. Open Terminal, change to that folder, and run:

```sh
shasum -a 256 -c Memivy_*.dmg.sha256
```

A result ending in `OK` means the file passed verification.

</details>

### 2. Set up your AI assistant

Choose either **Local CLI** (reuse an already signed-in official CLI on this Mac: **Codex CLI**, **Antigravity CLI (`agy`)**, **Claude Code**, or **Gemini CLI**) or **Online API** (official provider, relay, or self-hosted endpoint with tool calling).

![Set up your AI assistant: choose an API type, enter your settings, test, and save](docs/media/en/ai-setup.gif)

1. Open **Settings → AI & models → AI assistant**.
2. Choose **Local CLI** to pick an installed CLI, model, and reasoning effort—or choose **Online API** and enter your **Provider**, **API address**, **Model ID**, and **API Key**.
3. Click **Test connection**, then **Save settings** once the test passes.

Your chosen CLI subscription or API provider handles model usage and billing.

### 3. Enable local voice input (optional)

Return to **Settings → AI & models** to enable local voice input if you want to dictate notes. Keep Memivy open during the first download. Once downloaded, speech recognition runs completely on your Mac. No separate local embedding model download is needed anymore.

#### Voice input

Speak your thoughts, then review the text before sending. Download the 1.02 GB model on first use; the demo shows it already downloaded.

![Enable local voice input](docs/media/en/voice.gif)

1. Open **Voice input** and choose **On this Mac**.
2. Click **Download model** and wait for the download to finish.
3. Click **Enable Voice input**.

### 4. Start a conversation

This demo uses voice input. Allow microphone access when prompted the first time you record.

![Start a voice conversation: open, record, review, and send](docs/media/en/start-chat.gif)

1. Press the default voice shortcut, **Option+R**, to open the quick window and start recording. Say what's on your mind.
2. Press **Option+R** again to stop recording and wait for transcription to finish.
3. Review the text, then press **Command+Enter** to send it.

To type instead, press **Option+M** to open the quick window. **Enter** adds a new line; **Command+Enter** sends.

To revisit something, press **Option+R** and ask. Describe what you remember; you don't need to find the original conversation first.

### 5. Import existing notes

Open **All memories → Import**, choose UTF-8 Markdown (`.md`) or text (`.txt`) files, then confirm the selected files. You can import up to 32 files at once, with a 128 KiB limit per file and 2 MiB per batch. Invalid files are explained before import; identical content already imported into an active memory is skipped. Linked images are not imported.

The original text is saved locally and becomes searchable immediately, even without a model. Click **Organize this batch** when you want the AI assistant to read and organize it in a discussion. Review the resulting changes and undo receipts there; long batches may need another turn. File sources remain attached, and imported writing is not assumed to be your own statement.

## Connect other AI apps

To bring selected memories into any AI chat, click **Copy for AI** in the memory list or a memory's menu. Choose memories, preview and edit their full text, then copy it with source references. You can also use **Summarize background** with your configured AI model. The preview is saved locally as a draft; it does not change your memories. If a source changes or is deleted, review your selection and reload the preview before copying.

Through MCP, your other AI assistants can browse your memory catalog, search, read full memories, and capture new originals. The other app must support local MCP servers (stdio). The setup prompt enables proactive use across chats.

![Connect other AI apps: enable access, copy the setup prompt, and give it to your agent](docs/media/en/mcp.gif)

1. Open **Settings → External access** and turn on **Allow other AI apps to read and save memories**.
2. Click **Copy setup prompt** and send it to the assistant you want to connect. The prompt asks it to add this Mac’s MCP configuration and add a short Memivy section to its global instructions.
3. Follow the assistant’s reconnect or restart instructions. In a new chat, verify that all 4 tools (`wiki_index`, `wiki_read`, `wiki_search`, and `memory_capture`) are available, a read-only catalog lookup succeeds, and the assistant has loaded the Memivy section.

For manual setup, expand **Manual configuration** to copy the MCP settings. Copy the Memivy section from **View setup prompt** into the global instruction file or setting your assistant uses for your account, then follow step 3.

If you connected Memivy before 0.2.0, reconnect your MCP server to refresh cached tool definitions and send the updated setup prompt once so your assistant loads the 4-tool guidance. If you move Memivy, use a fresh copy of the prompt to update the executable path.

To stop access, turn off the switch in Memivy's **External access** settings.

## Back up, update, and uninstall

Your memories and originals live in `~/Memivy` by default (configurable in **Settings → Data & storage**). App settings, discussions, and search cache live in `~/Library/Application Support/com.memivy.app/`, and downloaded voice models live in `~/Library/Caches/com.memivy.app/models/`.

<details>
<summary>Back up and restore</summary>

Open **Settings → Data & storage** and click **Create backup** to export a portable ZIP archive. Backups include your memories, original notes, and collections, and exclude conversations, Trash, API keys, model settings, and downloaded models.

To restore, click **Choose backup**, review its contents, and confirm. Memivy backs up your current folder first, then replaces it with the selected backup and restarts. Model settings and the MCP switch keep their current values.

</details>

<details>
<summary>Update</summary>

1. Create a backup in **Settings → Data & storage**.
2. Quit Memivy. If other AI apps are connected, disconnect their Memivy MCP connections too.
3. Download the new DMG and replace Memivy in Applications with the new version.
4. Reopen Memivy, check that your memories and drafts are there, then reconnect your other AI apps.

Memivy checks for updates after startup and every 24 hours while running, then downloads them in the background. When an update is ready, click **Restart and update**. You can turn off automatic checking and downloading, or update manually, in **Settings → General → App updates**. Versions 0.1.2 and earlier need one manual installation first. The steps above remain available as a manual fallback. Keep your backup from before the update; an older version may not open a library updated by a newer version.

</details>

<details>
<summary>Uninstall</summary>

Turn off MCP access and remove Memivy's configuration from your other AI apps. Then quit Memivy and move it from Applications to Trash.

Removing the app leaves your library, settings, and downloaded models in place. To remove those too, back up anything you want to keep, then delete the two folders listed above. Memivy and Memivy Dev share the model cache. Backups saved elsewhere must be removed separately.

</details>

## Build from source

The [contributing guide](CONTRIBUTING.md#run-the-app-locally) covers dependencies, startup commands, and testing. The development app uses a separate library and can be installed alongside Memivy.

## Feedback and contributions

- Bugs and suggestions: [Open an issue](https://github.com/boh5/memivy/issues/new/choose).
- Code, documentation, and translations: Read the [contributing guide](CONTRIBUTING.md) before sending a PR.
- Security issues: Please report them [privately](SECURITY.md).

## License

[MIT](LICENSE)
