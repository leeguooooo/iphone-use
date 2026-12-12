# ESP32-S3 HID bridge

Firmware that makes an ESP32-S3 a keyboard and relative mouse for an iPhone,
driven from the Mac over the board's serial port or over Wi-Fi with the same
line protocol as the Android bridge (`docs/hid-input.md`).

Status: **verified over Bluetooth LE on an iPhone 14 (iOS 27.2)**: pairing,
the Home key, aimed taps (5–7 s each, landing about 0.03 of the screen off,
0.02–0.04 in the taps measured).
USB is verified only as far as the Mac enumerating the board as a HID device;
see the Lightning note below. Arduino core 3.3.12, NimBLE-Arduino 2.5.2.

## How it reaches the iPhone

- **USB** – plug the board's native USB-C port into the iPhone. A USB-C iPhone
  takes it directly. A Lightning iPhone needs the Lightning to USB Camera
  Adapter: a plain USB-C-to-Lightning cable joins two devices and nothing
  enumerates (`status` shows `usbbus=off` or `asleep`). The board asks for
  100 mA, which the adapter allows.
- **Bluetooth LE** – leave it unplugged from the phone, power it from any USB
  charger (or the Mac), and pair it as **"IU HID"** from
  Settings › Accessibility › Touch › AssistiveTouch › Devices › Bluetooth
  Devices. The main Bluetooth list does not offer it. It advertises as a
  mouse (appearance 0x03C2); as a generic HID device iOS did not list it.
  If the phone keeps a stale pairing, forget it there and pair again.

When both are available, USB wins. Either way **AssistiveTouch must be on**.
"Auto-Hide Pointer" (Settings › Accessibility › Pointer Control) can stay on:
the Mac wiggles the pointer before looking for it.

## Board

Any ESP32-S3 with native USB on a USB-C port and Wi-Fi: a Seeed XIAO ESP32S3,
or a dev module with two USB-C ports (one is a USB-to-UART bridge for the Mac,
the other the native USB for the iPhone). The classic ESP32 has no native USB;
ESP32-C3 has no USB OTG.

## Build and flash

```bash
arduino-cli config add board_manager.additional_urls https://espressif.github.io/arduino-esp32/package_esp32_index.json
arduino-cli core update-index
arduino-cli core install esp32:esp32@3.3.12
arduino-cli lib install "NimBLE-Arduino@2.5.2"
FQBN=esp32:esp32:esp32s3:USBMode=default,FlashSize=16M,CDCOnBoot=default   # dev module with 16 MB flash
arduino-cli compile --fqbn "$FQBN" -u -p /dev/cu.usbmodem* firmware/esp32-hid
```

`USBMode=default` is USB-OTG (TinyUSB), which the USB keyboard and mouse
need. On an Apple-silicon Mac the Arduino build tools need Rosetta
(`softwareupdate --install-rosetta`). For a XIAO ESP32S3 use
`esp32:esp32:XIAO_ESP32S3:USBMode=default`.

## Use it from the Mac

Over the serial port, with the board's UART port on the Mac (nothing to
configure):

```bash
iphone-use hid esp32 --serial /dev/cu.usbmodem5C843556271 --instance <name>
iphone-use hid calibrate --instance <name>
```

Over Wi-Fi, first set it up on the serial console
(`arduino-cli monitor -p /dev/cu.usbmodem* -c baudrate=115200`):

```
wifi <ssid> <password>
info
```

`info` prints the board's IP and its token. Then:

```bash
iphone-use hid esp32 <ip> --token <token> --instance <name>
iphone-use hid calibrate --instance <name>
```

`iphone-use hid status` shows the board's view:
`registered=1 host=<peer> usb=0|1 ble=0|1 id=<phone> links=<n> bonds=<ids> overflows=<n> usbbus=off|connected|asleep|mounted`.
`host` is the phone's private Bluetooth address, which changes per
connection; `id` is its identity address, the same as the phone's Bluetooth
address, which the daemon matches to tell paired iPhones apart. `links` is
the number of Bluetooth connections. `reboot` restarts the board.

The board serves one iPhone at a time and stops advertising while one is
connected, and a paired iPhone reconnects within a second of a disconnect.
To move it to another paired iPhone, `handoff [secs]` drops the connected
phone and turns it away for that long (default 60 s); the other iPhone then
reconnects by itself within a few seconds (or tap IU HID in AssistiveTouch ›
Devices › Bluetooth Devices). `iphone-use hid connect --take` does this.

`status` also lists the bonded phones (`bonds=`). The stack keeps each bonded
phone's notification subscriptions in a table of 8; one iPhone fills about
five, and on overflow the stack's default unpaired the other phone, so each
new pairing wiped the last one (that phone then said "Connection
Unsuccessful" and had to be forgotten and paired again). The firmware drops
the other phones' subscriptions instead and keeps their keys; a phone
subscribes again when it connects. `overflows=` counts these.

## Pacing over BLE

iOS scales a BLE mouse by the distance of each report, not by their timing
(on the iPhone 14: 4-unit reports move 3.7 pt per unit, 8-unit 4.2, 10-unit
4.5, 15-unit 7, 20-unit 5–7 and erratic; the same at 20 ms and 40 ms between
reports). So the firmware sends 8 units per report, 20 ms apart, which keeps
the mapping linear: about 86 units across and 177 down on an iPhone 14. That
is coarse (one unit is 4.5 pt), so a tap measures where the pointer landed and
corrects up to three times before pressing.
