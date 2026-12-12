# 2239: Mac App Store build exploration

Decision: recommend a go for a sandboxed Mac App Store variant built on the in-process core, subject to the owner accepting an ffmpeg-free feature set; the report is docs/MACOS_APP_STORE.md.

Why: the app spawns an unsandboxed core that shells out to ffmpeg, qlmanage and an extracted helper, none of which the App Sandbox allows, while the iOS build already embeds the core in-process.
