"""Protocol integration fixtures: no subscription, network or model charge."""
import asyncio
import json
import os
import importlib.util
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from types import SimpleNamespace
from unittest.mock import AsyncMock, patch

HELPER = Path(__file__).with_name('provider-cli.py').resolve()
spec=importlib.util.spec_from_file_location('bridge', HELPER)
bridge=importlib.util.module_from_spec(spec);spec.loader.exec_module(bridge)
class SubscriptionAccountIsolation(unittest.TestCase):
    def test_each_official_cli_reads_only_the_selected_home(self):
        with tempfile.TemporaryDirectory() as directory, patch.object(Path, 'home', return_value=Path(directory)):
            binary = Path(directory) / 'fixture-claude'
            binary.write_text("#!/usr/bin/python3\nimport os,pathlib,json\npath=pathlib.Path(os.environ['HOME'])/'fixture-login'\nprint(path.read_text() if path.exists() else '{}')\n")
            binary.chmod(0o700)
            with patch.dict(bridge.BIN, {'claude-code':str(binary)}), patch.dict(os.environ, {'ANTHROPIC_API_KEY':'fixture-only'}):
                legacy = bridge.environment('claude-code')
                def sign_in(env, name):
                    self.assertNotIn('ANTHROPIC_API_KEY', env)
                    (Path(env['HOME'])/'fixture-login').write_text(json.dumps({
                        'loggedIn':True,'authMethod':'claude.ai','email':name+'@example.test','orgId':'org'}))
                sign_in(legacy, 'personal')
                with patch.object(bridge,'ACCOUNT_SLOT','55d7a3d6-c36c-42b3-a4b7-44f4c395de78'):
                    named = bridge.environment('claude-code')
                    self.assertNotEqual(named['CLAUDE_CONFIG_DIR'],legacy['CLAUDE_CONFIG_DIR'])
                    self.assertFalse(bridge.account('claude-code','usage',{})['connected'])
                    sign_in(named, 'work')
                    identity=bridge.account('claude-code','account',{})['account_key']
                    with patch.object(bridge.time,'time',return_value=100):
                        bridge.claude_quota(named,identity,{'rateLimitType':'five_hour','utilization':1,'resetsAt':200})
                        status=bridge.account('claude-code','usage',{})
                        self.assertEqual(status['email'],'work@example.test')
                        self.assertEqual(status['windows'][0]['used'],1)
                        self.assertTrue(status['usage_cached'])
                        with patch.object(bridge, 'claude_live_quota', return_value=[]):
                            self.assertEqual(bridge.account('claude-code','usage',{})['windows'],[])
                        self.assertEqual(bridge.claude_quota(named,'b'*64),[])
                    with patch.object(bridge.time,'time',return_value=161):
                        self.assertEqual(bridge.claude_quota(named,identity),[])
                    with patch.object(bridge.time,'time',return_value=201):
                        self.assertEqual(bridge.account('claude-code','usage',{})['windows'],[])
                self.assertEqual(bridge.account('claude-code','usage',{})['email'],'personal@example.test')
                self.assertEqual(bridge.claude_quota(legacy,identity),[])

class ExpiredClaudeSignIn(unittest.TestCase):
    def test_saved_but_expired_sign_in_asks_to_reconnect(self):
        with tempfile.TemporaryDirectory() as directory, patch.object(Path, 'home', return_value=Path(directory)):
            binary = Path(directory) / 'fixture-claude'
            binary.write_text("#!/usr/bin/python3\nprint('{\"loggedIn\": false, \"authMethod\": \"none\"}')\n")
            binary.chmod(0o700)
            with patch.dict(bridge.BIN, {'claude-code':str(binary)}):
                fresh = bridge.account('claude-code','account',{})
                self.assertFalse(fresh['connected']);self.assertFalse(fresh['expired'])
                self.assertIn('Sign in', fresh['message'])
                env = bridge.environment('claude-code')
                saved = Path(env['CLAUDE_CONFIG_DIR'])/'.credentials.json'
                saved.parent.mkdir(parents=True, exist_ok=True);saved.write_text('{"fixture-secret": "never-returned"}')
                stale = bridge.account('claude-code','account',{})
                self.assertFalse(stale['connected']);self.assertTrue(stale['expired'])
                self.assertIn('Reconnect', stale['message'])
                self.assertNotIn('never-returned', json.dumps(stale))
                # Unreadable CLI output is not evidence that the session expired.
                binary.write_text("#!/usr/bin/python3\nprint('unexpected output')\n")
                self.assertFalse(bridge.account('claude-code','account',{})['expired'])

USAGE_REPLY={'subscription_type':'max','rate_limits_available':True,'rate_limits':{
    'five_hour':{'utilization':27,'resets_at':'2026-12-09T06:40:00.534347+00:00'},
    'seven_day':{'utilization':63.5,'resets_at':'2026-12-09T07:00:00Z'},
    'seven_day_opus':None,'limits':[{'display_name':None,'utilization':None}],
    'model_scoped':[{'display_name':'Fable','utilization':12,'resets_at':'2026-12-10T07:00:00+00:00'},{'display_name':'','utilization':5},{'display_name':'Bad','utilization':float('nan')}],
    'spend':{'enabled':True,'used':{'amount_minor':1250,'currency':'USD','exponent':2},'limit':{'amount_minor':5000,'currency':'USD','exponent':2}},
    'extra_usage':None}}
USAGE_FIXTURE = r'''#!/usr/bin/python3
import json,os,sys
from pathlib import Path
reply=json.loads(os.environ['USAGE_REPLY'])
seen=[]
for name in ('initialize','get_usage'):
    packet=json.loads(sys.stdin.readline());assert packet['type']=='control_request' and packet['request']['subtype']==name,packet
    if name=='get_usage': assert packet['request']['skip_behaviors'] is True
    seen.append(name)
    print(json.dumps({'type':'system','subtype':'status'}),flush=True)
    print(json.dumps({'type':'control_response','response':{'request_id':packet['request_id'],'subtype':'success','response':reply if name=='get_usage' else {'models':[]}}}),flush=True)
assert sys.stdin.read()=='', 'No paid user turn may be sent'
calls=Path(os.environ['HOME'])/'calls';calls.write_text(str(int(calls.read_text())+1 if calls.exists() else 1))
'''
class ClaudePlanUsage(unittest.TestCase):
    def test_reply_maps_plan_model_and_spend_windows(self):
        windows=bridge.claude_usage_windows(json.loads(json.dumps(USAGE_REPLY).replace('NaN','1e309')))
        self.assertEqual([(w['label'],w['minutes'],round(w['used'],3)) for w in windows],
            [('5 hours',300,.27),('Weekly',10080,.635),('Weekly · Fable',10080,.12),('Extra usage',None,.25)])
        self.assertEqual(windows[0]['resets_at'],1796798400)
        self.assertEqual(windows[1]['resets_at'],1796799600)
        self.assertNotIn('resets_at',windows[3])
        self.assertIsNone(bridge.claude_usage_windows({'rate_limits_available':False,'rate_limits':None}))
        self.assertIsNone(bridge.claude_usage_windows({'rate_limits_available':True,'rate_limits':None}))
        self.assertEqual(bridge.claude_usage_windows({'rate_limits_available':True,'rate_limits':{'five_hour':{'utilization':None,'resets_at':None}}}),[])
        capped=bridge.claude_usage_windows({'rate_limits_available':True,'rate_limits':{'five_hour':{'utilization':140,'resets_at':'soon'}}})
        self.assertEqual(capped,[{'label':'5 hours','minutes':300,'used':1,'limit':1}])
        mixed={'enabled':True,'used':{'amount_minor':1,'currency':'EUR','exponent':2},'limit':{'amount_minor':5,'currency':'USD','exponent':2}}
        self.assertEqual(bridge.claude_usage_windows({'rate_limits_available':True,'rate_limits':{'spend':mixed}}),[])
        missing={'enabled':True,'used':{'amount_minor':1},'limit':{'amount_minor':5}}
        self.assertEqual(bridge.claude_usage_windows({'rate_limits_available':True,'rate_limits':{'spend':missing}}),[])
        extra={'is_enabled':True,'used_credits':30,'monthly_limit':120,'utilization':None}
        self.assertEqual(bridge.claude_usage_windows({'rate_limits_available':True,'rate_limits':{'extra_usage':extra}})[0]['used'],.25)

    def test_weekly_model_and_app_windows_do_not_duplicate_or_override_a_hard_limit(self):
        windows=bridge.claude_usage_windows({'rate_limits_available':True,'rate_limits':{
            'seven_day_opus':{'utilization':100,'utilization_precise':99.9},
            'seven_day_sonnet':{'utilization':1,'utilization_precise':.7},
            'seven_day_oauth_apps':{'utilization':0},
            'model_scoped':[{'display_name':' Opus ','utilization':49},{'display_name':'Fable','utilization':27}]}})
        self.assertEqual([(w['label'],round(w['used'],3)) for w in windows],[
            ('Weekly · Opus',1),('Weekly · Sonnet',.007),('Weekly · OAuth apps',0),('Weekly · Fable',.27)])

    def test_cached_answer_expires_at_first_reset_and_live_stale_windows_are_omitted(self):
        identity='a'*64
        with tempfile.TemporaryDirectory() as d, patch.object(bridge,'claude_control',return_value={'usage':USAGE_REPLY}) as probe:
            env={'HOME':d}
            with patch.object(bridge.time,'time',return_value=1796798399):
                self.assertEqual(bridge.claude_live_quota(env,identity)[0]['label'],'5 hours')
            with patch.object(bridge.time,'time',return_value=1796798400):
                self.assertEqual([w['label'] for w in bridge.claude_live_quota(env,identity)],['Weekly','Weekly · Fable','Extra usage'])
                self.assertEqual(probe.call_count,2)
                bridge.claude_live_quota(env,'b'*64)
                self.assertEqual(probe.call_count,3)

    @patch.object(bridge.time,'time',return_value=1796798000)
    def test_cli_answers_once_per_minute_without_a_user_turn_then_falls_back(self, clock):
        identity='a'*64
        with tempfile.TemporaryDirectory() as d:
            binary=Path(d)/'fixture';binary.write_text(USAGE_FIXTURE);binary.chmod(0o755)
            env={'HOME':d,'PATH':'/usr/bin:/bin','USAGE_REPLY':json.dumps(USAGE_REPLY)}
            with patch.dict(bridge.BIN,{'claude-code':str(binary)}):
                first=bridge.claude_live_quota(env,identity)
                self.assertEqual(first[0]['label'],'5 hours')
                self.assertEqual(bridge.claude_live_quota(env,identity),first)
                self.assertEqual((Path(d)/'calls').read_text(),'1')
                self.assertIsNone(bridge.claude_live_quota(env,'not-an-identity'))
                clock.return_value+=61
                bridge.claude_live_quota(env,identity)
                self.assertEqual((Path(d)/'calls').read_text(),'2')
                (Path(d)/'quota-live.json').unlink()
                env['USAGE_REPLY']=json.dumps({'rate_limits_available':False,'rate_limits':None})
                self.assertIsNone(bridge.claude_live_quota(env,identity))
                self.assertFalse((Path(d)/'quota-live.json').exists())
            binary.write_text('#!/bin/sh\nexit 3\n')
            with patch.dict(bridge.BIN,{'claude-code':str(binary)}):
                self.assertIsNone(bridge.claude_live_quota(env,identity))

class KimiPlanUsage(unittest.TestCase):
    def test_plan_fetch_is_on_demand_and_only_reports_known_counts(self):
        payload={'usage':{'limit':100},'limits':[
            {'detail':{'limit':100,'used':None}}, {'limit':100,'used':False},
            {'limit':0,'used':0}, {'limit':100,'used':-1}, {'limit':100,'remaining':101},
            {'limit':100,'used':30,'reset_hint':'reset'},
            {'detail':{'limit':'100','used':0}}, {'limit':50,'remaining':'35','reset_hint':'resets in 2h'}]}
        def parse(data):
            # Match the pinned parser's missing -> zero default, after filtering.
            def row(item):
                d=item.get('detail',item)
                used=int(d['limit'])-int(d['remaining']) if 'remaining' in d else int(d.get('used') or 0)
                return SimpleNamespace(label='Limit',used=used,limit=int(d['limit']),reset_hint=d.get('reset_hint'))
            return row(data['usage']) if data['usage'] else None, [row(r) for r in data['limits']]
        fetch=AsyncMock(return_value=payload)
        model=SimpleNamespace(provider='kimi-code',display_name='Kimi')
        provider=SimpleNamespace(api_key=None,oauth=True)
        config=SimpleNamespace(models={'one':model,'two':model},providers={'kimi-code':provider})
        modules={
            'kimi_cli.config':SimpleNamespace(load_config=lambda:config),
            'kimi_cli.auth.oauth':SimpleNamespace(OAuthManager=lambda config:SimpleNamespace(resolve_api_key=lambda *_:'fixture')),
            'kimi_cli.ui.shell.usage':SimpleNamespace(_usage_url=lambda model:'fixture',_fetch_usage=fetch,_parse_usage_payload=parse)}
        with patch.dict(sys.modules,modules), patch.object(bridge,'emit') as emit:
            asyncio.run(bridge.kimi_status(False))
            fetch.assert_not_awaited()
            asyncio.run(bridge.kimi_status(True))
            fetch.assert_awaited_once()
            result=emit.call_args.args[0]
            self.assertEqual(len(result['data']),2)
            self.assertEqual([(w['used'],w['limit'],w['reset_hint']) for w in result['windows']],[(0,100,None),(15,50,'resets in 2h')])

class AttachedImages(unittest.TestCase):
    def test_claude_turn_carries_native_image_blocks(self):
        self.assertEqual(bridge.claude_content('hi', None), 'hi')
        self.assertEqual(bridge.claude_content('hi', ['data:image/png;base64,AAAA']), [
            {'type':'text','text':'hi'},
            {'type':'image','source':{'type':'base64','media_type':'image/png','data':'AAAA'}}])
        for bad in (['https://example.com/a.png'], ['data:image/svg+xml;base64,AAAA'], ['data:image/png;base64,AAAA']*9, 'data:image/png;base64,AAAA'):
            with self.assertRaises(ValueError): bridge.claude_content('hi', bad)
class UsageReconciliation(unittest.TestCase):
    def test_final_output_updates_same_receipt_without_double_counting_input(self):
        ledger=bridge.ClaudeUsageReconciliation()
        ledger.observe('first','m1',1,{'input_tokens':10,'cache_read_input_tokens':100,'output_tokens':2})
        ledger.observe('first','m2',2,{'input_tokens':20,'cache_read_input_tokens':200,'output_tokens':3})
        final={'input_tokens':30,'cache_read_input_tokens':300,'output_tokens':100}
        value=ledger.finish('first',final)
        self.assertEqual((value['request_id'],value['input_tokens'],value['cached_tokens'],value['output_tokens']),(2,220,200,98))
        self.assertIsNone(ledger.finish('first',final))
    def test_ambiguous_totals_and_other_turns_never_invent_usage(self):
        ledger=bridge.ClaudeUsageReconciliation()
        ledger.observe('first','m',1,{'input_tokens':10,'output_tokens':2})
        self.assertIsNone(ledger.finish('second',{'input_tokens':10,'output_tokens':100}))
        self.assertIsNone(ledger.finish('first',{'input_tokens':20,'output_tokens':100}))
        self.assertIsNone(ledger.finish('first',{'input_tokens':10,'output_tokens':1}))
        self.assertIsNone(ledger.finish('first',None))
    def test_repeated_message_receipt_replaces_instead_of_adding(self):
        ledger=bridge.ClaudeUsageReconciliation()
        for output in (1,2):ledger.observe('turn','m',1,{'input_tokens':10,'output_tokens':output})
        self.assertEqual(ledger.finish('turn',{'input_tokens':10,'output_tokens':8})['output_tokens'],8)

LAUNCH = r'''
import asyncio, importlib.util, json, os, sys
spec=importlib.util.spec_from_file_location('bridge',sys.argv[1]);m=importlib.util.module_from_spec(spec);spec.loader.exec_module(m)
m.BIN[sys.argv[3]]=sys.argv[2]
m.account=lambda *args: {'connected':True,'account_key':'a'*64,'data':[{'model':v,'supportedReasoningEfforts':[{'reasoningEffort':e} for e in m.EFFORTS]} for v in ('sonnet','claude-sonnet-5')]}
original=m.subprocess.run
def fixture(*args,**kwargs):
    if 'kimi-config' in args[0]: return subprocess_result()
    return original(*args,**kwargs)
class subprocess_result: returncode=0
m.subprocess.run=fixture
load=m.connector_module
def connectors():
    module=load();original=module.initialize
    async def initialize(child,*args,**kwargs): return await original(child,settle=0)
    module.initialize=initialize
    return module
m.connector_module=connectors
asyncio.run(m.worker(sys.argv[3]))
'''
FAKE = r'''#!/usr/bin/python3
import json,sys,subprocess
def emit(v): print(json.dumps(v),flush=True)
def read(): return json.loads(sys.stdin.readline())
if '--wire' in sys.argv:
    i=read(); assert i['method']=='initialize'
    names=[t['name'] for t in i['params']['external_tools']]
    emit({'jsonrpc':'2.0','id':'init','result':{'protocol_version':'1.10','external_tools':{'accepted':names,'rejected':[]}}})
    p=read(); assert p['method']=='prompt'
    emit({'method':'event','params':{'type':'TextPart','payload':{'type':'text','text':'Work'}}})
    emit({'method':'event','params':{'type':'TextPart','payload':{'type':'text','text':'ing. '}}})
    emit({'method':'request','id':'call-1','params':{'type':'ToolCallRequest','payload':{'id':'call-1','name':'remember','arguments':'{"text":"hello"}'}}})
    result=read(); assert result['result']['return_value']['is_error'] is True
    emit({'method':'event','params':{'type':'StatusUpdate','payload':{'token_usage':{'input_other':10,'input_cache_read':2,'output':4}}}})
    emit({'method':'event','params':{'type':'TextPart','payload':{'type':'text','text':'Declined.'}}})
    emit({'jsonrpc':'2.0','id':'prompt','result':{'status':'finished'}})
else:
    if '--model' not in sys.argv:
        packet=read();assert packet['request']['subtype']=='initialize'
        emit({'type':'control_response','response':{'request_id':packet['request_id'],'subtype':'success','response':{'models':[{'value':'sonnet','resolvedModel':'claude-sonnet-5','displayName':'Sonnet','supportsEffort':True,'supportedEffortLevels':['low','max']}]}}})
        assert not sys.stdin.readline(), 'Catalogue must not send a user turn'
        sys.exit()
    model=sys.argv[sys.argv.index('--model')+1]
    if model=='claude-sonnet-5': assert sys.argv[sys.argv.index('--effort')+1]=='max'
    else: assert '--effort' not in sys.argv
    assert sys.argv[sys.argv.index('--tools')+1]=='ToolSearch'
    assert '--restricted' in sys.argv and '--strict-mcp-config' not in sys.argv
    assert sys.argv[sys.argv.index('--permission-prompt-tool')+1]=='stdio'
    packet=read();assert packet['request']['subtype']=='initialize'
    assert set(packet['request']['hooks'])=={'PreToolUse','PostToolUse','PostToolUseFailure'}
    emit({'type':'control_response','response':{'request_id':packet['request_id'],'subtype':'success','response':{}}})
    packet=read();assert packet['request']['subtype']=='mcp_status'
    emit({'type':'control_response','response':{'request_id':packet['request_id'],'subtype':'success','response':{'mcpServers':[]}}})
    packet=read();assert packet['type']=='user' and packet['message']['content'].startswith('Remember hello.\n\nKindred saved connector configuration')
    assert '"preferred_source": "kindred"' in packet['message']['content']
    assert '--system-prompt' not in sys.argv
    assert open(sys.argv[sys.argv.index('--system-prompt-file')+1]).read().startswith('Use only supplied tools.')
    config=json.load(open(sys.argv[sys.argv.index('--mcp-config')+1]))['mcpServers']
    assert list(config)==['kindred']
    c=config['kindred'];child=subprocess.Popen([c['command'],*c['args']],stdin=subprocess.PIPE,stdout=subprocess.PIPE,text=True)
    def rpc(v): child.stdin.write(json.dumps(v)+'\n');child.stdin.flush();return json.loads(child.stdout.readline())
    assert rpc({'id':1,'method':'initialize','params':{'protocolVersion':'2025-03-26'}})['result']['capabilities']=={'tools':{}}
    names=[t['name'] for t in rpc({'id':2,'method':'tools/list'})['result']['tools']]
    assert 'remember' in names
    assert set('mcp__kindred__'+n for n in names)==set(sys.argv[sys.argv.index('--allowedTools')+1].split(','))
    emit({'type':'system','subtype':'init','mcp_servers':[{'name':'kindred','status':'connected'}],'tools':['mcp__kindred__'+n for n in names]})
    result=rpc({'id':3,'method':'tools/call','params':{'name':'remember','arguments':{'text':'hello'}}})
    assert result['result']['isError'] is True and result['result']['content'][0]['text']=='Declined'
    emit({'type':'assistant','message':{'id':'msg-1','usage':{'input_tokens':10,'output_tokens':4},'content':[{'type':'text','text':'Declined.'}]}})
    emit({'type':'result','subtype':'success','is_error':False})
    child.terminate();child.wait()
'''

class Bridge(unittest.TestCase):
    @unittest.skipUnless(os.environ.get('KINDRED_EXECUTOR_IMAGE_PATH'), 'Set actual executor capture path')
    def test_real_native_executor_image_through_claude_mcp_wire(self):
        import base64
        png=Path(os.environ['KINDRED_EXECUTOR_IMAGE_PATH']).read_bytes()
        self.exercise('claude-code',image='data:image/png;base64,'+base64.b64encode(png).decode())
    @unittest.skipUnless(os.environ.get('KINDRED_EXECUTOR_IMAGE_PATH'), 'Set actual executor capture path')
    def test_real_native_executor_image_through_kimi_wire(self):
        import base64
        png=Path(os.environ['KINDRED_EXECUTOR_IMAGE_PATH']).read_bytes()
        self.exercise('kimi-code',image='data:image/png;base64,'+base64.b64encode(png).decode())
    def test_account_inheritance_rejects_local_mcp_configuration_before_startup(self):
        with tempfile.TemporaryDirectory() as d:
            path=Path(d)/'.claude.json';env={'CLAUDE_CONFIG_DIR':d}
            bridge.verify_claude_connector_home(env)
            for data in [{'mcpServers':{'local':{'command':'unexpected'}}}, {'projects':{'/tmp':{'mcpServers':{'local':{'command':'unexpected'}}}}}]:
                path.write_text(json.dumps(data))
                with self.assertRaises(bridge.ToolBridgeError): bridge.verify_claude_connector_home(env)
            path.write_text(json.dumps({'projects':{'/tmp':{'mcpServers':{}}}}))
            bridge.verify_claude_connector_home(env)
    def test_claude_worker_allows_cleanup_after_its_result(self):
        self.exercise('claude-code',cleanup=True)
    def test_disconnected_claude_cannot_produce_a_fake_reply_or_execute_tools(self):
        self.exercise('claude-code',bad_bridge=True)
    def test_claude_rejects_missing_failed_or_incomplete_tool_bridge(self):
        spec=importlib.util.spec_from_file_location('bridge_test',HELPER);module=importlib.util.module_from_spec(spec);spec.loader.exec_module(module)
        good={'mcp_servers':[{'name':'kindred','status':'connected'}],'tools':['mcp__kindred__remember']}
        module.validate_claude_tools(good,{'remember':{}})
        for packet in [{},dict(good,tools=[]),dict(good,mcp_servers=[{'name':'kindred','status':'failed'}])]:
            with self.assertRaises(module.ToolBridgeError):module.validate_claude_tools(packet,{'remember':{}})

    def exercise(self,provider,model=None,effort='',error_packet=None,bad_bridge=False,cleanup=False,tool_count=1,max_steps=4,image=None,followup=False):
        with tempfile.TemporaryDirectory() as d:
            binary=Path(d)/'fixture';fixture=FAKE.replace("'name':'kindred','status':'connected'","'name':'kindred','status':'failed'") if bad_bridge else FAKE;fixture=fixture.replace('    child.terminate();child.wait()',"    child.terminate();child.wait()\n    import time;time.sleep(.15)\n    from pathlib import Path\n    Path(__file__).with_name('worker-cleaned').write_text('done')") if cleanup else fixture
            if image:
                fixture=fixture.replace("    result=read(); assert result['result']['return_value']['is_error'] is True", "    result=read(); assert result['result']['return_value']['is_error'] is True\n    import base64,struct\n    part=result['result']['return_value']['output'][1]\n    assert part['type']=='image_url'\n    png=base64.b64decode(part['image_url']['url'].split(',',1)[1]);assert struct.unpack('>II',png[16:24])==(1440,900)")
                fixture=fixture.replace("    assert result['result']['isError'] is True", "    import base64,struct\n    part=result['result']['content'][1]\n    assert part['type']=='image' and part['mimeType']=='image/png'\n    png=base64.b64decode(part['data']);assert struct.unpack('>II',png[16:24])==(1440,900)\n    assert result['result']['isError'] is True")
            if followup:
                fixture=fixture.replace("    emit({'jsonrpc':'2.0','id':'prompt','result':{'status':'finished'}})", "    emit({'jsonrpc':'2.0','id':'prompt','result':{'status':'finished'}})\n    next=read();assert next['method']=='prompt' and next['id']=='followup-offer-1' and next['params']['user_input']=='Exact followup user bytes'\n    emit({'method':'event','params':{'type':'TextPart','payload':{'type':'text','text':'Followup answer.'}}})\n    emit({'jsonrpc':'2.0','id':next['id'],'result':{'status':'finished'}})")
                fixture=fixture.replace("    emit({'type':'result','subtype':'success','is_error':False})", "    emit({'type':'result','subtype':'success','is_error':False,'uuid':'original-result'})\n    next=read();assert next['type']=='user' and next['message']['role']=='user' and next['message']['content']=='Exact followup user bytes'\n    emit({'type':'system','subtype':'init','mcp_servers':[{'name':'kindred','status':'connected'}],'tools':['mcp__kindred__'+n for n in names]})\n    emit({'type':'assistant','message':{'id':'msg-2','content':[{'type':'text','text':'Followup answer.'}]}})\n    emit({'type':'result','subtype':'success','is_error':False,'uuid':'followup-result'})")
            binary.write_text(fixture if error_packet is None else FAKE.replace("    emit({'type':'result','subtype':'success','is_error':False})", "    emit("+repr(error_packet)+")\n    emit({'type':'result','subtype':'error_during_execution','is_error':True})"));binary.chmod(0o755)
            child=subprocess.Popen([sys.executable,'-c',LAUNCH,str(HELPER),str(binary),provider],stdin=subprocess.PIPE,stdout=subprocess.PIPE,stderr=subprocess.PIPE,text=True)
            start={'protocol':1,'provider':provider,'model':model or ('sonnet' if provider=='claude-code' else 'kimi'),'reasoning_effort':effort,'instructions':'Use only supplied tools.','prompt':'Remember hello.','max_steps':max_steps,
                   'tools':[{'name':'remember','description':'Remember text','inputSchema':{'type':'object','properties':{'text':{'type':'string'}},'required':['text']}}]}
            if followup:start['followup_protocol']=1
            start['tools'] += [dict(start['tools'][0],name='extra_'+str(i)) for i in range(tool_count-1)]
            child.stdin.write(json.dumps(start)+'\n');child.stdin.flush()
            events=[]
            for _ in range(20):
                line=child.stdout.readline()
                if not line: break
                frame=json.loads(line);events.append(frame)
                if frame['type']=='connector_catalogue':
                    self.assertEqual(frame['account_key'],'a'*64)
                    child.stdin.write(json.dumps({'type':'tool_result','id':'connector-context','result':{'preferred_source':'kindred'}})+'\n');child.stdin.flush()
                if frame['type']=='tool_call':
                    self.assertEqual(frame['args'],{'text':'hello'})
                    child.stdin.write(json.dumps({'type':'tool_result','id':frame['id'],'result':dict({'text':'Declined','failed':True},**({'image':image} if image else {}))})+'\n');child.stdin.flush()
                if frame['type']=='turn_complete':
                    self.assertTrue(followup);self.assertIn(frame['input_id'],('initial','offer-1'))
                    decision={'type':'turn_decision','id':'turn-'+frame['input_id']}
                    decision.update({'offer_id':'offer-1','prompt':'Exact followup user bytes'} if frame['input_id']=='initial' else {'finish':True})
                    child.stdin.write(json.dumps(decision)+'\n');child.stdin.flush()
                if frame['type']=='complete': break
            child.stdin.close();child.wait(timeout=10)
            errors=child.stderr.read();child.stdout.close();child.stderr.close()
            if cleanup:self.assertEqual((Path(d)/'worker-cleaned').read_text(),'done')
            if bad_bridge:
                self.assertNotEqual(child.returncode,0)
                self.assertFalse(any(e['type'] in ('ready','assistant','tool_call','complete') for e in events))
                self.assertIn('ToolBridgeError',errors);return
            if error_packet is not None:
                self.assertNotEqual(child.returncode,0)
                replies=[e for e in events if e['type']=='assistant']
                self.assertEqual(replies[0]['text'],'Declined.');self.assertFalse(replies[0]['is_error'])
                self.assertEqual(replies[-1]['text'],'Diagnostic only');self.assertTrue(replies[-1]['is_error'])
                self.assertFalse(any(e['type']=='complete' for e in events));return
            self.assertEqual(child.returncode,0,errors)
            self.assertEqual(sum(e['type']=='tool_call' for e in events),1)
            self.assertEqual(sum(e['type']=='ready' for e in events),1)
            self.assertEqual(events[-1]['type'],'complete',events)
            self.assertEqual(events[-1]['output'],('Declined.' if provider=='claude-code' else 'Working.\nDeclined.')+('\nFollowup answer.' if followup else ''))
            if followup:self.assertEqual([e['input_id'] for e in events if e['type']=='turn_complete'],['initial','offer-1'])
            self.assertEqual(sum(e['type']=='assistant' for e in events),(1 if provider=='claude-code' else 2)+(1 if followup else 0))
            receipt=next(e for e in events if e['type']=='usage');self.assertEqual(receipt['cost_source'],'subscription')
            self.assertEqual(receipt['output_tokens'],4)
            self.assertEqual(next(e for e in events if e['type']=='ready').get('reasoning_effort',''),effort)
    def test_claude_official_mcp_transport_preserves_denial(self): self.exercise('claude-code')
    def test_claude_pinned_model_and_max_effort_reach_cli(self): self.exercise('claude-code','claude-sonnet-5','max')
    def test_large_tool_catalogue_with_unlimited_calls(self):
        for provider in ['claude-code','kimi-code']:
            with self.subTest(provider=provider): self.exercise(provider,tool_count=80,max_steps=0)

    def test_kimi_wire_protocol_preserves_text_and_denial(self): self.exercise('kimi-code')

    def test_claude_diagnostics_keep_explicit_error_provenance(self):
        for marker in [{'error':'authentication_failed'},{'is_error':True}]:
            with self.subTest(marker=marker):
                self.exercise('claude-code',error_packet={'type':'assistant',**marker,'message':{'content':[{'type':'text','text':'Diagnostic only'}]}})

    def test_long_stream_is_not_limited_by_packet_count(self):
        final = "    emit({'type':'result','subtype':'success','is_error':False})"
        self.assertIn(final, FAKE)
        fixture = FAKE.replace(final, "    for _ in range(10050): emit({'type':'system','subtype':'status'})\n" + final)
        with patch(__name__ + '.FAKE', fixture):
            self.exercise('claude-code')

    def test_claude_followup_uses_native_user_packet_same_process(self):
        self.exercise('claude-code',followup=True)
    def test_kimi_followup_uses_native_prompt_same_process(self):
        self.exercise('kimi-code',followup=True)

    def test_catalogue_uses_control_request_without_user_turn(self):
        with tempfile.TemporaryDirectory() as d:
            binary=Path(d)/'fixture';binary.write_text(FAKE);binary.chmod(0o755)
            original=bridge.BIN['claude-code'];bridge.BIN['claude-code']=str(binary)
            try: rows=bridge.claude_models({'HOME':d,'PATH':'/usr/bin:/bin'})
            finally: bridge.BIN['claude-code']=original
            self.assertEqual([r['model'] for r in rows],['sonnet','claude-sonnet-5'])
            self.assertEqual([e['reasoningEffort'] for e in rows[0]['supportedReasoningEfforts']],['low','max'])

    def test_catalogue_preserves_context_and_rejects_unknown_choices(self):
        rows=bridge.normalize_claude_models([
            {'value':'opus[1m]','resolvedModel':'claude-opus-5[1m]','displayName':'Opus','supportsEffort':True,'supportedEffortLevels':['low','high','invented']},
            {'value':'haiku','resolvedModel':'claude-haiku-4-5-20251001','displayName':'Haiku'},
            {'value':'claude-fable-5-1[1m]','resolvedModel':'claude-fable-5-1','displayName':'Fable','description':'Requires usage credits'},
        ])
        self.assertEqual(len(rows),len(set(r['model'] for r in rows)))
        visible=[r for r in rows if not r['advanced']]
        self.assertEqual([r['model'] for r in visible],['opus[1m]','haiku','claude-fable-5-1[1m]'])
        self.assertFalse(any('pinned' in r['displayName'] or 'current' in r['displayName'] for r in visible))
        self.assertTrue(next(r for r in rows if r['model']=='claude-opus-5[1m]')['advanced'])
        self.assertEqual(next(r for r in rows if r['model']=='claude-fable-5-1[1m]')['selectionKind'],'fixed')
        self.assertNotIn('claude-fable-5-1',[r['model'] for r in rows])
        self.assertIn('Requires usage credits',next(r for r in rows if r['model']=='claude-fable-5-1[1m]')['description'])
        bridge.claude_selection(rows,'opus','high')
        bridge.claude_selection(rows,'haiku','')
        for model,effort in [('haiku','high'),('opus','max'),('unknown',''),('opus','ultracode')]:
            with self.assertRaises(bridge.SelectionError): bridge.claude_selection(rows,model,effort)

    def test_catalogue_allows_inflight_auth_cleanup_before_returning(self):
        with tempfile.TemporaryDirectory() as d:
            binary=Path(d)/'fixture'
            binary.write_text('''#!/usr/bin/python3
import json,os,sys,time
from pathlib import Path
root=Path(os.environ['HOME']);lock=root/'refresh.lock';lock.mkdir()
packet=json.loads(sys.stdin.readline())
print(json.dumps({'type':'control_response','response':{'request_id':packet['request_id'],'subtype':'success','response':{'models':[{'value':'haiku','displayName':'Haiku'}]}}}),flush=True)
assert sys.stdin.read() == '', 'No paid user turn may be sent'
time.sleep(.15)
lock.rmdir()
(root/'finished').write_text('graceful')
''')
            binary.chmod(0o755)
            original=bridge.BIN['claude-code'];bridge.BIN['claude-code']=str(binary)
            try: self.assertEqual(bridge.claude_models({'HOME':d,'PATH':'/usr/bin:/bin'})[0]['model'],'haiku')
            finally: bridge.BIN['claude-code']=original
            self.assertEqual((Path(d)/'finished').read_text(),'graceful')
            self.assertFalse((Path(d)/'refresh.lock').exists())

if __name__=='__main__': unittest.main()
