Output "assets/demo.gif"

Set Shell "bash"
Set FontFamily "Maple Mono NF CN"
Set FontSize 16
Set Width 1000
Set Height 640
Set Padding 20
Set Theme "Catppuccin Mocha"
Set Framerate 20
Set CursorBlink false

# The demo has a queue of its own, and stand-ins for nvidia-smi and python.
Set TypingSpeed 0ms
Hide
Type 'export GQ_STATE_DIR="$(mktemp -d)"; export GQ_RUNTIME_DIR="$GQ_STATE_DIR"'
Enter
Type 'export PATH="$PWD/assets/demo:$PWD/target/release:$PATH"'
Enter
Type "export PS1='$ '"
Enter
Type 'clear'
Enter
Show
Sleep 400ms
Set TypingSpeed 40ms

Type "gq"
Enter
Sleep 3s

Type "clear"
Enter
Type "for seed in 1 2 3 4; do gq add -- python train.py --seed $seed; done"
Enter
Sleep 2.5s

Type "gq"
Enter
Sleep 4.5s

Type "clear"
Enter
Type "gq log 1"
Enter
Sleep 2s

Type "gq cancel 1"
Enter
Sleep 2s

Type "gq status"
Enter
Sleep 4s

Set TypingSpeed 0ms
Hide
Type 'gq cancel --all --force; rm -r "$GQ_STATE_DIR"'
Enter
Sleep 1s
