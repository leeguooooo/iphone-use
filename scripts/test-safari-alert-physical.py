#!/usr/bin/env python3
"""Opt-in Safari dialog proof on an explicit physical candidate Runner.

Requires a running isolated candidate daemon and its per-launch native token.
Never recovers a Runner or dismisses an alert without the synthetic text match.
"""
import argparse,hashlib,json,os,sys,threading,time,urllib.error,urllib.parse,urllib.request,uuid
from pathlib import Path
from http.server import BaseHTTPRequestHandler,ThreadingHTTPServer
from mcp_probe_peer import Peer,payload
from runner_auth import authorization
parser=argparse.ArgumentParser(description=__doc__)
for key in ['udid','daemon-url','runner-url','host-address']:parser.add_argument('--'+key,required=True)
for key in ['mcp','runner-token-file','out']:parser.add_argument('--'+key,type=Path,required=True)
args=parser.parse_args()
if not __debug__:raise SystemExit('physical proof requires assertions')
out=args.out.resolve();out.mkdir(mode=0o700,parents=True,exist_ok=False)
nonce=uuid.uuid4().hex;token=args.runner_token_file.read_text().strip();events=[];cases=[];owned=False
state={'script_sha256':hashlib.sha256(Path(__file__).read_bytes()).hexdigest(),'device_id_sha256':hashlib.sha256(args.udid.encode()).hexdigest(),'scope':'physical Safari SFDialog through source-built MCP/daemon/Runner; independent webpage callbacks','cases':cases,'passed':False}
def save():(out/'result.json').write_text(json.dumps(state,indent=2)+'\n')
class Page(BaseHTTPRequestHandler):
 def log_message(self,*a):pass
 def do_GET(self):
  split=urllib.parse.urlsplit(self.path);q=urllib.parse.parse_qs(split.query)
  if split.path=='/'+nonce+'/receipt':
   events.append(q);self.send_response(200);self.end_headers();self.wfile.write(b'ok');return
  if split.path!='/'+nonce:self.send_error(404);return
  mode=q['mode'][0];case=q['case'][0]
  script={'alert':'alert("IPU471 alert");const answer="closed";','confirm':'const answer=String(confirm("IPU471 confirm"));','prompt':'const answer=String(prompt("IPU471 prompt","seed"));'}[mode]
  raw=('<!doctype html><meta name="viewport" content="width=device-width"><title>IPU471 physical</title><h1>IPU471 physical</h1><script>setTimeout(()=>{'+script+'fetch("/'+nonce+'/receipt?case='+case+'&answer="+encodeURIComponent(answer))},800)</script>').encode()
  self.send_response(200);self.send_header('Content-Type','text/html');self.end_headers();self.wfile.write(raw)
server=ThreadingHTTPServer(('0.0.0.0',0),Page);threading.Thread(target=server.serve_forever,daemon=True).start()
env={k:v for k,v in os.environ.items() if not k.startswith(('IPHONE_USE_','PHONE_REMOTE_','IPU_'))};env.update(IPHONE_USE_URL=args.daemon_url,IPHONE_USE_OWNER='physical-alert-'+nonce[:12],IPHONE_USE_MCP_PREWARM='0')
peer=Peer([str(args.mcp.resolve())],env,out/'mcp.log')
opener=urllib.request.build_opener(urllib.request.ProxyHandler({}))
def native(path):
 req=urllib.request.Request(args.runner_url+path,headers={'Authorization':authorization(token,'GET',path,b'')})
 try:
  with opener.open(req,timeout=20) as r:return r.status,json.load(r)
 except urllib.error.HTTPError as e:return e.code,json.load(e)
def call(name,arguments):
 try:r=peer.request('tools/call',{'name':name,'arguments':arguments},timeout=60)
 except TimeoutError:r=peer.wait(60)
 tool,text,body=payload(r);assert not tool.get('isError'),text[:1200];return body
try:
 current=call('phone_status',{})
 assert current.get('drivable') is True and current.get('udid')==args.udid and current.get('backend')=='direct' and current.get('managed_runner') is False and current.get('owner') is None and current.get('control_lease') is None,'target/owner mismatch'
 state['device']={k:v for k,v in current['device'].items() if k!='name'}
 assert call('phone_hold',{'secs':600}).get('ok') is True;owned=True
 specs=[(mode,action,expected,observe) for observe in (False,True) for mode,action,expected in [('alert','dismiss','closed'),('confirm','dismiss','false'),('confirm','accept','true'),('prompt','dismiss','null'),('prompt','accept','seed'),('confirm','named','true')]]
 for i,(mode,action,expected,observe) in enumerate(specs):
  case=str(i);url='http://'+args.host_address+':'+str(server.server_port)+'/'+nonce+'?mode='+mode+'&case='+case
  assert call('phone_run_steps',{'steps':[{'kind':'open_url','url':url}],'observe':False}).get('ok') is True
  until=time.monotonic()+10
  while True:
   status,before=native('/alert')
   if status==200 and before.get('value',{}).get('text')=='IPU471 '+mode:break
   assert time.monotonic()<until,'synthetic alert not confirmed; no alert action sent';time.sleep(.2)
  if i==0:
   source_status,source=native('/source?format=json&max_depth=32&max_nodes=1500&extension_calls=0')
   types=set()
   def visit(n):
    if isinstance(n,dict):
     if n.get('type'):types.add(n['type'])
     for child in n.get('children',[]):visit(child)
   visit(source.get('value',{}));state['native_source_before']={'status':source_status,'types':sorted(types)};save()
  step={'kind':'alert'}
  if action=='named':step['button']=before['value']['buttons'][-1]
  else:step['action']=action
  arguments={'steps':[step]}
  if not observe:arguments['observe']=False
  body=call('phone_run_steps',arguments)
  until=time.monotonic()+5
  while not any(e.get('case')==[case] for e in events):
   assert time.monotonic()<until,'alert return callback missing; do not replay';time.sleep(.1)
  receipt=[e for e in events if e.get('case')==[case]];after_status,_=native('/alert')
  record={'mode':mode,'action':action,'default_observe':observe,'ok':body.get('ok'),'after_status':after_status,'receipt':receipt,'passed':body.get('ok') is True and after_status==404 and len(receipt)==1 and receipt[0].get('answer')==[expected]};cases.append(record);save();print(json.dumps(record),flush=True);assert record['passed']
 state['passed']=len(cases)==12;save()
finally:
 if owned:
  try:
   call('phone_shortcut',{'name':'home'});call('phone_release_owner',{});state['cleanup']={'home_acknowledged':True,'owner_release_acknowledged':True}
  except Exception as e:state['cleanup_error']=str(e)
 peer.close();server.shutdown();server.server_close();save()
