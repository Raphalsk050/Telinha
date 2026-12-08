# Telinha release notes
## Features

1. Two people in a call in the same room no longer hear their own voice come back through the other's microphone. Telinha measures how late that echo arrives (up to 2 s, measured again four times a second), turns it down only while it is nothing but the echo, and leaves calls with people elsewhere as they were. The debug window shows it as "Retorno da sua voz".

## Improvements

1. Telinha and its capture engine ask Windows for 1 ms timers and not to slow them down while out of sight, so the voice leaves at an even pace with the window minimized or behind a game, and a screen share keeps its pace while the person sharing plays.
2. The capture engine runs above normal priority while it shares a screen encoded on the video card.

## Fixes

1. The debug window showed the "Chamada" tab twice.
