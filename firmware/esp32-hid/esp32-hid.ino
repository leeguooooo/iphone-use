// iPhone Use HID bridge for ESP32-S3.
//
// The board is a keyboard + relative mouse for an iPhone (AssistiveTouch
// pointer) in one of two ways, chosen at run time:
//   * USB HID when its native USB port is plugged into the iPhone
//     (USB-C directly; Lightning through the camera adapter);
//   * BLE HID otherwise: pair it from the iPhone as "IU HID" (Settings >
//     Accessibility > Touch > AssistiveTouch > Devices > Bluetooth Devices;
//     the main Bluetooth list does not offer it), and power the board from
//     any USB charger.
// The Mac sends commands over its serial port (115200 baud, the board's
// USB-to-UART port) or over Wi-Fi (TCP 7777), the same line protocol as the
// Android bridge (docs/hid-input.md). Every TCP client must first send
// `auth <token>`; the token is generated on first boot and shown, with the IP,
// by the serial command `info`.
//
// Serial-only commands:
//   wifi <ssid> <password>   save Wi-Fi credentials and connect
//   token <new-token>        replace the token
//   info                     IP address, token, HID state
//
// Build: Arduino core for ESP32 3.x, board "ESP32S3 Dev Module" (or XIAO
// ESP32S3), USB Mode "USB-OTG (TinyUSB)", USB CDC On Boot "Enabled";
// library NimBLE-Arduino 2.x. See README.md.

#include <Arduino.h>
#include <Preferences.h>
#include <WiFi.h>
#include "USB.h"
#include "USBHID.h"
#include "tusb.h"
#include <NimBLEDevice.h>
#include <NimBLEHIDDevice.h>
#include "nimble/nimble/host/include/host/ble_hs.h"  // ble_store_util_*

static const char* VERSION = "1";
static const uint16_t PORT = 7777;
static const int PACE_VERSION = 3;
static const int HOME_REPORTS = 40;
// Pointer pacing: every report of a move is one vector of length <= step,
// interval ms apart; iOS accelerates by report speed, so a constant speed
// keeps travel proportional to units. Over USB reports arrive on time (10
// units / 8 ms). Over Bluetooth they are delivered per connection event and
// would arrive in bursts, so BLE uses the Android bridge's 20 units / 40 ms.
unsigned long lastCommand = 0;
unsigned long rebootAt = 0;

// Report 1: boot keyboard (modifiers, reserved, 6 keys).
// Report 2: mouse (3 buttons, dx, dy, wheel), relative, -127..127.
// Report 3: consumer control.
static const uint8_t REPORT_MAP[] = {
  0x05,0x01,0x09,0x06,0xA1,0x01,0x85,0x01,
  0x05,0x07,0x19,0xE0,0x29,0xE7,0x15,0x00,0x25,0x01,0x75,0x01,0x95,0x08,0x81,0x02,
  0x95,0x01,0x75,0x08,0x81,0x01,
  0x95,0x06,0x75,0x08,0x15,0x00,0x25,0x65,0x05,0x07,0x19,0x00,0x29,0x65,0x81,0x00,
  0xC0,
  0x05,0x01,0x09,0x02,0xA1,0x01,0x85,0x02,0x09,0x01,0xA1,0x00,
  0x05,0x09,0x19,0x01,0x29,0x03,0x15,0x00,0x25,0x01,0x95,0x03,0x75,0x01,0x81,0x02,
  0x95,0x01,0x75,0x05,0x81,0x01,
  0x05,0x01,0x09,0x30,0x09,0x31,0x09,0x38,0x15,0x81,0x25,0x7F,0x75,0x08,0x95,0x03,0x81,0x06,
  0xC0,0xC0,
  // Report 3: consumer control, one 16-bit usage (AC Home 0x0223).
  0x05,0x0C,0x09,0x01,0xA1,0x01,0x85,0x03,0x15,0x00,0x26,0xFF,0x03,
  0x19,0x00,0x2A,0xFF,0x03,0x75,0x10,0x95,0x01,0x81,0x00,0xC0,
};

// ---- USB HID -------------------------------------------------------------

USBHID usbHid;

class BridgeUsb : public USBHIDDevice {
 public:
  BridgeUsb() { usbHid.addDevice(this, sizeof(REPORT_MAP)); }
  uint16_t _onGetDescriptor(uint8_t* dst) override {
    memcpy(dst, REPORT_MAP, sizeof(REPORT_MAP));
    return sizeof(REPORT_MAP);
  }
  bool send(uint8_t id, const uint8_t* data, size_t len) { return usbHid.SendReport(id, data, len); }
};

BridgeUsb usbDev;

// ---- BLE HID -------------------------------------------------------------

NimBLEHIDDevice* bleHid = nullptr;
NimBLECharacteristic* bleKeyboard = nullptr;
NimBLECharacteristic* bleMouse = nullptr;
NimBLECharacteristic* bleConsumer = nullptr;
NimBLEServer* bleServer = nullptr;

// Ask the stack, not a flag: iOS may open a new connection after pairing
// before it drops the old one.
bool bleLinked() { return bleServer && bleServer->getConnectedCount() > 0; }
#define bleConnected bleLinked()

String blePeerAddr() {
  if (!bleLinked()) return "-";
  return String(bleServer->getPeerInfo(0).getAddress().toString().c_str());
}

// The bonded phone's identity address: the same for every connection, unlike
// the private address above, so the Mac can tell which iPhone is connected.
String blePeerId() {
  if (!bleLinked()) return "-";
  return String(bleServer->getPeerInfo(0).getIdAddress().toString().c_str());
}

// `handoff`: the phone given up and until when it may not come back. A bonded
// iPhone reconnects within a second of a disconnect, so the board turns it
// away for a while to let another paired iPhone connect.
String handedOff = "";
unsigned long handedOffUntil = 0;

bool turnedAway(NimBLEServer* server, NimBLEConnInfo& info) {
  if (handedOff.length() == 0 || (long)(millis() - handedOffUntil) >= 0) return false;
  if (String(info.getIdAddress().toString().c_str()) != handedOff) return false;
  server->disconnect(info.getConnHandle());
  return true;
}

// Bonded phones' identity addresses, comma-separated. The stack keeps only a
// few (CONFIG_BT_NIMBLE_MAX_BONDS) and drops the oldest for a new one.
String bleBonds() {
  String out = "";
  for (int i = 0; i < NimBLEDevice::getNumBonds(); i++) {
    if (i) out += ",";
    out += NimBLEDevice::getBondedAddress(i).toString().c_str();
  }
  return out.length() ? out : "-";
}

// The stack stores, per bonded phone, its keys and its notification
// subscriptions (CCCDs), at most 8 subscriptions in all. One iPhone takes
// about five, so a second phone overflows the table, and the stack's default
// answer is to unpair the other phone: each new pairing wiped the last one.
// Drop the other phones' subscriptions instead and keep their keys; a phone
// subscribes again when it connects.
int storeOverflows = 0;

class DeviceCallbacks : public NimBLEDeviceCallbacks {
  int onStoreStatus(struct ble_store_status_event* event, void* arg) override {
    if (event->event_code != BLE_STORE_EVENT_OVERFLOW) return 0;
    storeOverflows++;
    if (event->overflow.obj_type != BLE_STORE_OBJ_TYPE_CCCD)
      return NimBLEDeviceCallbacks::onStoreStatus(event, arg);
    const ble_addr_t& keep = event->overflow.value->cccd.peer_addr;
    ble_addr_t peers[MYNEWT_VAL(BLE_STORE_MAX_BONDS)];
    int count = 0;
    if (ble_store_util_bonded_peers(peers, &count, MYNEWT_VAL(BLE_STORE_MAX_BONDS)) != 0) return 1;
    bool freed = false;
    for (int i = 0; i < count; i++) {
      if (ble_addr_cmp(&peers[i], &keep) == 0) continue;
      union ble_store_key key = {};
      key.cccd.peer_addr = peers[i];
      freed |= ble_store_util_delete_all(BLE_STORE_OBJ_TYPE_CCCD, &key) == 0;
    }
    return freed ? 0 : NimBLEDeviceCallbacks::onStoreStatus(event, arg);
  }
};

class ServerCallbacks : public NimBLEServerCallbacks {
  void onConnect(NimBLEServer* server, NimBLEConnInfo& info) override {
    if (!turnedAway(server, info)) return;
    NimBLEDevice::startAdvertising();
  }
  // The identity of a bonded phone using a private address is known once
  // the link is encrypted.
  void onAuthenticationComplete(NimBLEConnInfo& info) override { turnedAway(bleServer, info); }
  void onDisconnect(NimBLEServer* server, NimBLEConnInfo& info, int reason) override {
    if (server->getConnectedCount() == 0) NimBLEDevice::startAdvertising();
  }
};

void setupBle() {
  NimBLEDevice::init("IU HID");
  NimBLEDevice::setDeviceCallbacks(new DeviceCallbacks());
  NimBLEDevice::setSecurityAuth(true, false, true);  // bond, no MITM (no display), secure connections
  NimBLEDevice::setSecurityIOCap(BLE_HS_IO_NO_INPUT_OUTPUT);
  bleServer = NimBLEDevice::createServer();
  bleServer->setCallbacks(new ServerCallbacks());
  bleHid = new NimBLEHIDDevice(bleServer);
  bleHid->setManufacturer("iphone-use");
  bleHid->setPnp(0x02, 0x303A, 0x4001, 0x0100);
  bleHid->setHidInfo(0x00, 0x01);
  bleHid->setReportMap((uint8_t*)REPORT_MAP, sizeof(REPORT_MAP));
  bleKeyboard = bleHid->getInputReport(1);
  bleMouse = bleHid->getInputReport(2);
  bleConsumer = bleHid->getInputReport(3);
  bleHid->setBatteryLevel(100);
  bleHid->startServices();
  NimBLEAdvertising* adv = NimBLEDevice::getAdvertising();
  adv->setAppearance(0x03C2);  // mouse: iOS does not list a generic HID device
  adv->addServiceUUID(bleHid->getHidService()->getUUID());
  adv->setName("IU HID");
  adv->start();
}

// ---- Reports -------------------------------------------------------------

// A locked or sleeping iPhone suspends USB; reports sent then can stall. Ask
// it to wake up first, and give up quickly if it does not (from
// esp32-iphone-agent).
bool usbReady() {
  if (tud_mounted() && tud_suspended()) {
    tud_remote_wakeup();
    for (int i = 0; i < 50 && tud_suspended(); i++) delay(10);
  }
  return tud_mounted() && !tud_suspended() && usbHid.ready();
}
// BLE: 8 units per report, 20 ms apart. iOS scales a BLE mouse by the
// distance of each report, not by their timing (measured on an iPhone 14,
// iOS 27.2: 4-unit reports 3.7 pt/unit, 8: 4.2, 10: 4.5, 15: 7, 20: 5–7 and
// erratic; the same at 20 ms and 40 ms), so small reports keep the mapping
// linear and the interval only sets the speed.
int paceStep() { return usbReady() ? 10 : 8; }
int paceInterval() { return usbReady() ? 8 : 20; }

// Prefer USB when the iPhone has mounted it; else BLE when connected.
bool sendReport(uint8_t id, const uint8_t* data, size_t len) {
  if (usbReady()) return usbDev.send(id, data, len);
  if (bleConnected) {
    NimBLECharacteristic* c = id == 1 ? bleKeyboard : id == 2 ? bleMouse : bleConsumer;
    c->setValue(data, len);
    return c->notify();
  }
  return false;
}

uint8_t buttons = 0;

bool mouse(int dx, int dy, int wheel) {
  uint8_t r[4] = {buttons, (uint8_t)(int8_t)dx, (uint8_t)(int8_t)dy, (uint8_t)(int8_t)wheel};
  return sendReport(2, r, sizeof(r));
}

int clampi(int v, int lim) { return v < -lim ? -lim : (v > lim ? lim : v); }

String hostName() {
  if (usbReady()) return "usb";
  if (bleConnected) return blePeerAddr();
  return "-";
}

// ---- Settings ------------------------------------------------------------

Preferences prefs;
String token;

void loadToken() {
  token = prefs.getString("token", "");
  if (token.length() < 8) {
    char buf[33];
    for (int i = 0; i < 16; i++) sprintf(buf + 2 * i, "%02x", (uint8_t)esp_random());
    token = String(buf);
    prefs.putString("token", token);
  }
}

void connectWifi() {
  String ssid = prefs.getString("ssid", "");
  if (ssid.isEmpty()) return;
  WiFi.begin(ssid.c_str(), prefs.getString("pass", "").c_str());
}

// ---- Commands ------------------------------------------------------------

// Split on spaces: up to 6 words.
int words(const String& line, String* out, int max) {
  int n = 0, i = 0, len = line.length();
  while (i < len && n < max) {
    while (i < len && line[i] == ' ') i++;
    if (i >= len) break;
    int j = i;
    while (j < len && line[j] != ' ') j++;
    out[n++] = line.substring(i, j);
    i = j;
  }
  return n;
}

String handle(const String& line) {
  lastCommand = millis();
  String a[6];
  int n = words(line, a, 6);
  if (n == 0) return "err empty";
  const String& c = a[0];
  if (c == "hello") return String("ok iphone-use-hid ") + VERSION + " esp32";
  if (c == "status")
    return String("ok registered=1 host=") + hostName() + " usb=" + (usbReady() ? 1 : 0) + " ble=" + (bleConnected ? 1 : 0) + " id=" + blePeerId() + " links=" + (bleServer ? bleServer->getConnectedCount() : 0) + " bonds=" + bleBonds() + " overflows=" + storeOverflows +
           " usbbus=" + (!tud_connected() ? "off" : !tud_mounted() ? "connected" : tud_suspended() ? "asleep" : "mounted");
  if (c == "pair" || c == "connect")
    return usbReady() || bleConnected ? "ok" : "err pair from the iPhone: Settings > Accessibility > Touch > AssistiveTouch > Devices > Bluetooth Devices > IU HID (or plug the board into the iPhone)";
  if (c == "disconnect") return "err not supported";
  if (c == "handoff") {
    // handoff [SECS]: drop the connected iPhone and keep it away for SECS
    // (default 60) so another paired iPhone can connect.
    if (!bleConnected) return "err no iPhone is connected over Bluetooth";
    String id = blePeerId();
    handedOff = id;
    handedOffUntil = millis() + 1000UL * (n > 1 ? constrain(a[1].toInt(), 5, 600) : 60);
    for (auto handle : bleServer->getPeerDevices()) bleServer->disconnect(handle);
    return String("ok ") + id;
  }
  if (c == "ping") return "ok";
  if (c == "pace") return String("ok ") + PACE_VERSION;
  if (c == "home") {
    // Into the top-left corner: left first, then up along the left edge
    // (riding the top edge from the right can open Control Center).
    for (int i = 0; i < HOME_REPORTS; i++) { mouse(-127, 0, 0); delay(2); }
    for (int i = 0; i < HOME_REPORTS; i++) { mouse(0, -127, 0); delay(2); }
    return "ok";
  }
  if (c == "move" && n >= 3) {
    // move DX DY [SPEED [INTERVAL]]: reports of one vector, the rounding
    // carried so the sum is exact.
    long dx = a[1].toInt(), dy = a[2].toInt();
    int step = n > 3 ? constrain(a[3].toInt(), 1, 40) : paceStep();
    int interval = n > 4 ? constrain(a[4].toInt(), 2, 100) : paceInterval();
    long reports = (long)ceil(hypot((double)dx, (double)dy) / step);
    // iOS accelerates by the time since the previous report: an empty report
    // one interval ahead gives the first vector the same speed as the rest
    // (without it the first report went half as far again, at random).
    if (!mouse(0, 0, 0)) return "err send failed";
    delay(interval);
    for (long i = 0; i < reports; i++) {
      int sx = (int)(lround((double)dx * (i + 1) / reports) - lround((double)dx * i / reports));
      int sy = (int)(lround((double)dy * (i + 1) / reports) - lround((double)dy * i / reports));
      if (!mouse(sx, sy, 0)) return String("err send failed after ") + i + " reports";
      delay(interval);
    }
    return "ok";
  }
  if (c == "press") { buttons |= 1; return mouse(0, 0, 0) ? "ok" : "err send failed"; }
  if (c == "release") { buttons = 0; return mouse(0, 0, 0) ? "ok" : "err send failed"; }
  if (c == "click") {
    buttons |= 1;
    bool ok = mouse(0, 0, 0);
    delay(60);
    buttons = 0;
    return ok & mouse(0, 0, 0) ? "ok" : "err send failed";
  }
  if (c == "scroll" && n >= 2) return mouse(0, 0, clampi(a[1].toInt(), 127)) ? "ok" : "err send failed";
  if (c == "homescreen") {
    uint8_t home[2] = {0x23, 0x02}, none[2] = {0, 0};
    bool ok = sendReport(3, home, 2);
    delay(40);
    return ok & sendReport(3, none, 2) ? "ok" : "err send failed";
  }
  if (c == "consumer" && n >= 2) {
    // consumer USAGE [HOLD_MS]: one consumer-control usage (0x223 = Home).
    int usage = strtol(a[1].c_str(), nullptr, 0) & 0x3FF;
    uint8_t r[2] = {(uint8_t)usage, (uint8_t)(usage >> 8)}, none[2] = {0, 0};
    bool ok = sendReport(3, r, 2);
    int hold = n > 2 ? a[2].toInt() : 40;  // -1: leave it down until "consumer 0"
    if (usage == 0 || hold < 0) return ok ? "ok" : "err send failed";
    delay(min(hold, 2000));
    return ok & sendReport(3, none, 2) ? "ok" : "err send failed";
  }
  if (c == "reboot") {
    rebootAt = millis() + 200;  // after the reply has gone out
    return "ok";
  }
  if (c == "key" && n >= 3) {
    uint8_t r[8] = {0};
    r[0] = a[1].toInt();
    r[2] = a[2].toInt();
    int hold = n > 3 ? constrain(a[3].toInt(), 0, 2000) : 20;
    bool ok = sendReport(1, r, 8);
    delay(hold);
    uint8_t up[8] = {0};
    ok &= sendReport(1, up, 8);
    return ok ? "ok" : "err send failed";
  }
  return "err unknown command";
}

String handleSerial(const String& line) {
  String a[3];
  int n = words(line, a, 3);
  if (n >= 2 && a[0] == "wifi") {
    prefs.putString("ssid", a[1]);
    prefs.putString("pass", n > 2 ? a[2] : "");
    connectWifi();
    return "ok saved; connecting";
  }
  if (n >= 2 && a[0] == "token") {
    if (a[1].length() < 8) return "err token must be at least 8 characters";
    token = a[1];
    prefs.putString("token", token);
    return "ok";
  }
  if (n >= 1 && a[0] == "info")
    return String("ok ip=") + (WiFi.status() == WL_CONNECTED ? WiFi.localIP().toString() : String("-")) +
           " port=" + PORT + " token=" + token + " host=" + hostName();
  return handle(line);
}

// ---- TCP -----------------------------------------------------------------

WiFiServer tcp(PORT);
WiFiClient client;
bool clientAuthed = false;
String clientLine, serialLine;

void pollTcp() {
  if (!client || !client.connected()) {
    WiFiClient next = tcp.accept();
    if (next) {
      client = next;
      client.setNoDelay(true);
      clientAuthed = false;
      clientLine = "";
    }
    return;
  }
  while (client.available()) {
    char ch = client.read();
    if (ch == '\r') continue;
    if (ch != '\n') {
      if (clientLine.length() < 200) clientLine += ch;
      continue;
    }
    String line = clientLine;
    clientLine = "";
    line.trim();
    if (line.isEmpty()) continue;
    String reply;
    if (line == "hello") {
      reply = handle(line) + (clientAuthed ? "" : " auth");
    } else if (line.startsWith("auth ")) {
      clientAuthed = line.substring(5) == token;
      reply = clientAuthed ? "ok" : "err bad token";
    } else if (!clientAuthed) {
      reply = "err auth first";
    } else {
      reply = handle(line);
    }
    client.print(reply + "\n");
  }
}

void pollSerial() {
  while (Serial.available()) {
    char ch = Serial.read();
    if (ch == '\r') continue;
    if (ch != '\n') {
      if (serialLine.length() < 200) serialLine += ch;
      continue;
    }
    String line = serialLine;
    serialLine = "";
    line.trim();
    if (!line.isEmpty()) Serial.println(handleSerial(line));
  }
}

void setup() {
  Serial.begin(115200);
  prefs.begin("iphone-use", false);
  loadToken();
  usbHid.begin();
  USB.productName("IU HID");
  USB.manufacturerName("iphone-use");
  // A Lightning camera adapter refuses devices that ask for more than 100 mA.
  USB.usbPower(100);
  USB.begin();
  setupBle();
  // The TCP server needs the network stack up even before Wi-Fi is configured.
  WiFi.mode(WIFI_STA);
  WiFi.setHostname("iphone-use-hid");
  connectWifi();
  tcp.begin();
}

// An idle Bluetooth link slows its connection events; the first reports after
// a pause then arrive as a burst that iOS accelerates. For a while after each
// command, an empty mouse report every 30 ms keeps it active (BLE only).
unsigned long lastKeepalive = 0;

void keepalive() {
  unsigned long now = millis();
  if (!bleConnected || usbHid.ready() || now - lastCommand > 30000 || now - lastKeepalive < 30) return;
  lastKeepalive = now;
  mouse(0, 0, 0);
}

void loop() {
  pollSerial();
  pollTcp();
  keepalive();
  if (rebootAt && millis() > rebootAt) ESP.restart();
  delay(1);
}
