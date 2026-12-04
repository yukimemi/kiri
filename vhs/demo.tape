Output demo.gif

Set Shell bash
Set Theme "Catppuccin Mocha"
Set FontFamily "Noto Sans Mono CJK JP"
Set FontSize 20
Set Width 960
Set Height 540
Set Padding 20
Set TypingSpeed 70ms
Set Framerate 20
Set WaitTimeout 10s

# Show fuzzy matching, then refine a Japanese query and mark two results.
Sleep 1s
Type `kiri files --multi | sed "s|$PWD/||"`
Enter
Wait+Screen /10 \/ 10/
Sleep 1s
Type "rdme"
Wait+Screen /1 \/ 10/
Sleep 1s
Ctrl+U
Type "giji"
Wait+Screen /3 \/ 10/
Sleep 1s
Type " !draft"
Wait+Screen /2 \/ 10/
Sleep 1s
Tab
Wait+Screen /1 marked/
Sleep 750ms
Tab
Wait+Screen /2 marked/
Sleep 1500ms
Enter
Wait+Screen /(?m)^docs\/議事録-2025\.md/
Wait+Screen /(?m)^docs\/議事録-2026\.md/
Sleep 3s

# Pipe data into the noninteractive matcher.
Type `printf '%s\n' main.rs main_test.rs README.md | kiri --filter 'main !test'`
Enter
Wait+Screen /(?m)^main\.rs/
Sleep 4s
