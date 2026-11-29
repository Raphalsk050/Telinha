# Telinha release notes
## Features

None.

## Improvements

1. When the capture engine refuses to start, the reason it gives is now kept in the app's log.

## Fixes

1. After updating itself, Telinha kept running the capture engine of the previous version, so a share encoded on the processor stopped at once with code 1. The updated app now always uses its own engine.
