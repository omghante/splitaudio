# splitaudio

Route Linux audio sources independently to the left or right channel of a stereo output device via PipeWire.

## Install & Uninstall

```bash
# Install
./scripts/install.sh

# Uninstall
./scripts/uninstall.sh
```

## Commands

```bash
splitaudio device                      # List available output devices
splitaudio use "JBL TUNE520BT"         # Select output device and play a test chime
splitaudio delete "JBL TUNE520BT"      # Remove saved output device

splitaudio list                        # List active audio streams (apps & Firefox tabs)
splitaudio -L spotify                  # Route Spotify to LEFT channel
splitaudio -R firefox                  # Route Firefox to RIGHT channel
splitaudio -L auto                     # Route all other streams to LEFT channel
splitaudio -R "https://youtube.com/..." # Play URL audio on RIGHT channel

splitaudio -v -L 80                    # Set LEFT channel volume to 80%
splitaudio -v -R 50                    # Set RIGHT channel volume to 50%

splitaudio status                      # Show selected device, manager state, and active routes
splitaudio -D reset                    # Reset routing to normal stereo (keeps saved device)
splitaudio stop                        # Stop the background manager
```
