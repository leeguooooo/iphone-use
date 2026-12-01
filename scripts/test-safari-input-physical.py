#!/usr/bin/env python3
"""Opt-in physical Safari input proof against an already running candidate daemon.

Requires explicit device UDID, reachable Mac LAN address, source-built MCP and
native bridge source. Opens one synthetic page, sends 500 non-secret characters,
checks page input events at every safe continuation, then goes Home and releases
its own lease. Does not configure, build, sign, install or recover any Runner.
"""
import argparse,os,sys,json,time,uuid,hashlib,threading,urllib.parse
from pathlib import Path
from http.server import BaseHTTPRequestHandler,ThreadingHTTPServer
sys.path.insert(0,str(Path(__file__).resolve().parent))
from mcp_probe_peer import Peer,payload
parser=argparse.ArgumentParser(description=__doc__)
parser.add_argument('--udid',required=True)
parser.add_argument('--multiline',action='store_true',help='use a textarea and a 12-line Unicode payload')
parser.add_argument('--daemon-url',required=True)
parser.add_argument('--mcp',type=Path,required=True)
parser.add_argument('--host-address',required=True)
parser.add_argument('--bridge-source',type=Path,required=True)
parser.add_argument('--daemon',type=Path,required=True)
parser.add_argument('--base-revision',required=True)
parser.add_argument('--out',type=Path,required=True)
args=parser.parse_args()
root=args.out.resolve();root.mkdir(mode=0o700,parents=True,exist_ok=False)
nonce=uuid.uuid4().hex;latest={};reports=[];passed=False;lease_acquired=False
field_kind='TextView' if args.multiline else 'TextField'
if not __debug__: raise SystemExit('physical proof requires assertions')
for binary in [args.mcp,args.daemon,args.bridge_source]:assert binary.is_file()

class Page(BaseHTTPRequestHandler):
 def log_message(self,*a): pass
 def do_GET(self):
  if self.path!='/'+nonce:self.send_error(404);return
  raw=('''<!doctype html><meta name="viewport" content="width=device-width"><title>IPU physical test</title><h1>IPU physical test</h1><label for="input">IPU physical input</label><input id="input" aria-label="IPU physical input" autocomplete="off" autocorrect="off" style="font-size:20px;width:90%"><script>const field=document.getElementById('input');let seq=0;function report(){fetch('/'''+nonce+'''/receipt',{method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify({seq:++seq,value:field.value,focused:document.activeElement===field})})}field.addEventListener('input',report);field.addEventListener('focus',report);report();</script>''').encode()
  if args.multiline:raw=raw.replace(b'<input id="input"',b'<textarea id="input"').replace(b'style="font-size:20px;width:90%">',b'style="font-size:20px;width:90%"></textarea>')
  self.send_response(200);self.send_header('Content-Type','text/html');self.end_headers();self.wfile.write(raw)
 def do_POST(self):
  if self.path!='/'+nonce+'/receipt':self.send_error(404);return
  data=json.loads(self.rfile.read(int(self.headers.get('Content-Length','0'))));assert isinstance(data.get('value'),str)
  if data.get('seq',0)>latest.get('seq',-1):latest.clear();latest.update(data)
  self.send_response(200);self.end_headers();self.wfile.write(b'ok')
server=ThreadingHTTPServer(('0.0.0.0',0),Page);threading.Thread(target=server.serve_forever,daemon=True).start()
env={k:v for k,v in os.environ.items() if not k.startswith(('IPHONE_USE_','PHONE_REMOTE_','IPU_'))};env.update(IPHONE_USE_URL=args.daemon_url,IPHONE_USE_OWNER='physical-input-'+nonce[:12],IPHONE_USE_MCP_PREWARM='0')
p=Peer([str(args.mcp.resolve())],env,root/'physical-input-mcp.log')
def call(name,args):
 start=time.monotonic();reply=p.request('tools/call',{'name':name,'arguments':args},timeout=90);result,text,body=payload(reply)
 reports.append({'tool':name,'is_error':result.get('isError',False),'elapsed_ms':round((time.monotonic()-start)*1000),'ok':body.get('ok'),'error':body.get('error'),'confirmed':body.get('characters_confirmed'),'uncertain':body.get('characters_uncertain'),'remaining':len(body.get('remaining_text',''))})
 print(json.dumps(reports[-1]),flush=True)
 return result,body,text
try:
 r,s,_=call('phone_status',{});assert s.get('drivable') is True and s['udid']==args.udid and s.get('backend')=='direct' and s.get('managed_runner') is False and s.get('owner') is None and s.get('control_lease') is None
 r,b,t=call('phone_hold',{'secs':600});assert not r.get('isError') and b.get('ok') is True,t[:1000]
 lease_acquired=True
 url='http://'+args.host_address+':'+str(server.server_port)+'/'+nonce
 r,b,t=call('phone_run_steps',{'steps':[{'kind':'open_url','url':url},{'kind':'wait_for','expect':{'present':[{'label':'IPU physical input','kind':field_kind}]},'timeout_ms':15000}]});assert not r.get('isError'),t[:1000]
 r,b,t=call('phone_elements',{'query':'IPU physical input'}); assert not r.get('isError'),t[:1000]
 r,b,t=call('phone_run_steps',{'steps':[{'kind':'tap_locator','locator':{'label':'IPU physical input','kind':field_kind}}]});assert not r.get('isError'),t[:1200]
 until=time.monotonic()+8
 while not latest.get('focused'):
  assert time.monotonic()<until,'page focus not confirmed; no typing';time.sleep(.1)
 text=('\n'.join('第'+str(i)+'行：'+('字'*20)+'😀' for i in range(1,13)) if args.multiline else '字'*500); offset=0; seen=set();continuations=0
 r,b,t=call('phone_type',{'text':text,'budget_ms':6000,'observe':False})
 while b.get('ok') is not True:
  assert b.get('error')=='text_partially_typed',str(b)[:1200]
  assert b.get('continuation_safe') is True and b.get('characters_uncertain')==0
  offset+=b['characters_confirmed'];tok=b['continue_token'];assert tok not in seen;seen.add(tok)
  assert b.get('remaining_text')==text[offset:]
  until=time.monotonic()+5
  while latest.get('value')!=text[:offset]:
   assert time.monotonic()<until,'independent page value mismatched safe boundary';time.sleep(.1)
  continuations+=1;assert continuations<=8
  r,b,t=call('phone_type',{'continue_token':tok,'observe':False})
 until=time.monotonic()+8
 while latest.get('value')!=text:
  assert time.monotonic()<until,'independent final page value mismatched';time.sleep(.1)
 result={'passed':True,'base_revision':args.base_revision,'native_bridge_sha256':hashlib.sha256(args.bridge_source.read_bytes()).hexdigest(),'daemon_sha256':hashlib.sha256(args.daemon.read_bytes()).hexdigest(),'mcp_sha256':hashlib.sha256(args.mcp.read_bytes()).hexdigest(),'script_sha256':hashlib.sha256(Path(__file__).read_bytes()).hexdigest(),'device':s.get('device'),'device_id_sha256':hashlib.sha256(args.udid.encode()).hexdigest(),'scope':'physical Safari HTML text input via source-built MCP, daemon and native Runner; independent page input events','scalars':len(text),'utf16_units':len(text.encode('utf-16-le'))//2,'newlines':text.count('\n'),'field_kind':field_kind,'value_sha256':hashlib.sha256(latest['value'].encode()).hexdigest(),'continuations':continuations,'calls':reports}
 passed=True
 (root/'physical-input-result.json').write_text(json.dumps(result,indent=2));print('PHYSICAL INPUT PASSED',flush=True)
finally:
 (root/'last-input-observation.json').write_text(json.dumps({'latest_length':len(latest.get('value','')),'latest_sha256':hashlib.sha256(latest.get('value','').encode()).hexdigest(),'seq':latest.get('seq'),'passed':passed,'offset':globals().get('offset'),'calls':reports},indent=2))
 if lease_acquired:
  try:call('phone_shortcut',{'name':'home'})
  except Exception as e:print('home cleanup requires inspection',type(e).__name__)
  try:call('phone_release_owner',{})
  except Exception as e:print('lease cleanup requires inspection',type(e).__name__)
 p.close();server.shutdown()
