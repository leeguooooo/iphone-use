# ESP32-S3 HID bridge

Firmware that makes an ESP32-S3 a keyboard and relative mouse for an iPhone,
driven from the Mac over Wi-Fi with the same line protocol as the Android
bridge (`docs/hid-input.md`).

Status: **compiles (Arduino core 3.3.12, NimBLE-Arduino 2.5.2); not yet verified
on hardware.** The Android bridge is.

## How it reaches the iPhone

- **USB** – plug the board's native USB-C port into the iPhone (USB-C iPhones
  directly; Lightning iPhones through the Lightning to USB Camera Adapter).
  The phone powers the board.
- **Bluetooth LE** – leave it unplugged from the phone, power it from any USB
  charger, and pair "iPhone Use HID" in the iPhone's Bluetooth settings.

When both are available, USB wins. Either way AssistiveTouch must be on.

## Board

Any ESP32-S3 with native USB on its USB-C port and Wi-Fi, for example a Seeed
XIAO ESP32S3. The classic ESP32 has no native USB; ESP32-C3 has no USB OTG.

## Build and flash

```bash
arduino-cli config add board_manager.additional_urls https://espressif.github.io/arduino-esp32/package_esp32_index.json
arduino-cli core update-index
arduino-cli core install esp32:esp32@3.3.12
arduino-cli lib install "NimBLE-Arduino@2.5.2"
arduino-cli compile --fqbn esp32:esp32:XIAO_ESP32S3:USBMode=default firmware/esp32-hid
arduino-cli upload  --fqbn esp32:esp32:XIAO_ESP32S3:USBMode=default -p /dev/cu.usbmodem* firmware/esp32-hid
```

`USBMode=default` is USB-OTG (TinyUSB), which the USB keyboard and mouse
need. On an Apple-silicon Mac the Arduino build tools need Rosetta
(`softwareupdate --install-rosetta`).

(Use `esp32:esp32:esp32s3:USBMode=default` for a generic ESP32-S3 dev module.)

## Configure

With the board still on the Mac, open the serial port at 115200 baud
(`arduino-cli monitor -p /dev/cu.usbmodem* -c baudrate=115200`) and send:

```
wifi <ssid> <password>
info
```

`info` prints the board's IP and its token. Then on the Mac:

```bash
iphone-use hid esp32 <ip> --token <token> --instance <name>
iphone-use hid calibrate --instance <name>
```
