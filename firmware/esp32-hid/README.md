# ESP32-S3 HID bridge

Firmware that makes an ESP32-S3 a keyboard and relative mouse for an iPhone,
driven from the Mac over Wi-Fi with the same line protocol as the Android
bridge (`docs/hid-input.md`).

Status: **not yet verified on hardware.** The Android bridge is.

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
arduino-cli core install esp32:esp32@3.3.0     # Arduino core for ESP32 3.x
arduino-cli lib install "NimBLE-Arduino@2.3.0"
arduino-cli compile --fqbn esp32:esp32:XIAO_ESP32S3:USBMode=default,CDCOnBoot=cdc firmware/esp32-hid
arduino-cli upload  --fqbn esp32:esp32:XIAO_ESP32S3:USBMode=default,CDCOnBoot=cdc -p /dev/cu.usbmodem* firmware/esp32-hid
```

(Use `esp32:esp32:esp32s3` for a generic ESP32-S3 dev module.)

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
