# fkorea: notes for agents

This is the website of fkorea. **It also has an Android version and an iOS version. When you change something here, do not forget to make the same change there.**

| Folder | What it is | Repo |
|---|---|---|
| `../fkorea-android` | Android app (plain Java) | https://github.com/hifebriansyah/fkorea-android |
| `../fkorea-ios` | iOS app (Swift, SwiftUI) | https://github.com/hifebriansyah/fkorea-ios |

- Nothing is shared by code: each project has its own copy, so every change has to be made by hand in each one.
- Keep the same in all three: the server API (`src/server.rs` and `src/remote.rs` in the website project), the lists, the player (subtitles, next episode, speeds), the texts, and the colours.
- Episodes are known by the drama site's id. The number is only a label and can have a part (12.5), so never count with it: the next episode is the next one in the list.
- A change that only concerns this platform (a build setting, a platform bug) stays here. Say so when you finish.
- If you cannot change or test another version now, tell the user which one is behind and what is missing.
- Each project is its own git repo: commit in each one, and keep each `README.md` current.
