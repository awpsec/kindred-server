"""Offline LAN helper tests. No host interfaces, Tailscale daemon or network used."""
import asyncio
import json
from pathlib import Path
import shutil
import socket
import ssl
import subprocess
import tempfile
import unittest
from unittest.mock import AsyncMock, MagicMock, Mock, patch

import kindred_routes as routes


HOST = 'kindred.example.ts.net'
KEY = HOST + ':9446'
TAIL = '100.64.1.1'
LAN = '192.168.50.8'
PEER = '192.168.50.12'


def config(**changes):
    example = Path(__file__).with_name('kindred-routes.example.json')
    return routes.Config(**{**json.loads(example.read_text()), **changes})


def status():
    return {'BackendState': 'Running', 'Self': {
        'DNSName': HOST + '.', 'Online': True, 'TailscaleIPs': [TAIL, 'fd7a:115c:a1e0::1'],
    }}


def serve():
    return {'TCP': {'9446': {'HTTPS': True}}, 'Web': {KEY: {
        'Handlers': {'/': {'Proxy': 'http://127.0.0.1:7340'}}
    }}}


class Inventory(unittest.TestCase):
    def test_config_requires_explicit_private_access_and_dedicated_origin(self):
        for change in [
            {'interfaces': []}, {'interfaces': ['*']}, {'allowed_sources': []},
            {'allowed_sources': ['0.0.0.0/0']}, {'allowed_sources': ['100.64.0.0/10']},
            {'allowed_sources': ['fc00::/7']}, {'allowed_sources': ['192.168.0.3/24']},
            {'origin': 'https://' + KEY + '/'}, {'origin': 'https://user@' + KEY},
            {'origin': 'http://' + KEY}, {'origin': 'https://' + HOST + ':443'}, {'backend_port': 0},
        ]:
            with self.subTest(change=change), self.assertRaises(ValueError):
                config(**change)

    def test_ip_json_optional_family_selected_interfaces_and_families(self):
        links = [
            {'ifname': 'enp3s0', 'addr_info': [
                {'local': LAN}, {'local': LAN, 'family': 'inet'}, {'local': 'fd10::1'},
                {'local': 'fd10::2', 'temporary': True}, {'local': '10.1.1.1', 'deprecated': True},
                {'local': '0.0.0.0'}, {'local': '169.254.44.1'}, {'local': '127.0.0.1'},
                {'local': '192.0.2.1'}, {'local': 'fe80::1'}, {'local': '2001:db8::1'},
                {'local': TAIL}, {'local': 'fd7a:115c:a1e0::1'},
            ]},
            {'ifname': 'docker0', 'addr_info': [{'local': '172.17.0.1'}]},
            {'ifname': 'eth1', 'operstate': 'DOWN', 'addr_info': [{'local': '192.168.50.4'}]},
        ]
        self.assertEqual(routes.lan_bindings(config(), links), {LAN: 'enp3s0'})
        both = config(interfaces=['enp3s0', 'eth1'], allowed_sources=[PEER + '/32', 'fd10::/64'])
        self.assertEqual(routes.lan_bindings(both, links), {LAN: 'enp3s0', 'fd10::1': 'enp3s0'})

    def test_active_self_and_dedicated_serve_only(self):
        data, settings = status(), serve()
        settings['TCP']['443'] = {'HTTPS': True}
        settings['Web'][HOST + ':443'] = {'Handlers': {'/': {'Proxy': 'http://127.0.0.1:9000'}}}
        data['Self']['TailscaleIPs'] += [TAIL, LAN, '203.0.113.8']
        self.assertEqual(routes.serve_addresses(config(), data, settings), [TAIL, 'fd7a:115c:a1e0::1'])
        for change in [{'DNSName': 'other.ts.net.'}, {'Online': False}]:
            with self.assertRaises(ValueError):
                routes.serve_addresses(config(), {**data, 'Self': {**data['Self'], **change}}, settings)
        with self.assertRaises(ValueError):
            routes.serve_addresses(config(), {**data, 'BackendState': 'Stopped'}, settings)
        for change in [
            {'AllowFunnel': {KEY: True}}, {'TCP': {'9446': {'TCPForward': '127.0.0.1:7340'}}},
            {'Web': {**settings['Web'], 'other.ts.net:9446': {}}},
            {'Web': {KEY: {'Handlers': {'/': {'Proxy': 'http://127.0.0.1:7341'}}}}},
            {'Web': {KEY: {'Handlers': {**settings['Web'][KEY]['Handlers'], '/extra': {}}}}},
            {'Foreground': {'session': serve()}}, {'Services': {'svc:other': serve()}},
        ]:
            with self.subTest(change=change), self.assertRaises(ValueError):
                routes.serve_addresses(config(), data, {**settings, **change})

    def test_check_health_pins_self_socket_and_validates_hostname_and_kindred(self):
        with (patch.object(socket, 'create_connection') as connect,
              patch.object(ssl, 'create_default_context') as context,
              patch.object(routes.http.client, 'HTTPResponse') as response):
            reply = response.return_value.__enter__.return_value
            reply.status = 200
            reply.getheader.return_value = 'c9c19a83-aa2f-4863-b676-366a427ecb83'
            reply.read.return_value = b'{"status":"ok"}'
            self.assertTrue(routes.healthy(config(), TAIL))
            connect.assert_called_once_with((TAIL, 9446), 3, source_address=(TAIL, 0))
            self.assertEqual(context.return_value.wrap_socket.call_args.kwargs, {'server_hostname': HOST})
            reply.status = 302
            self.assertFalse(routes.healthy(config(), TAIL))
            reply.status = 200
            reply.getheader.return_value = ''
            self.assertFalse(routes.healthy(config(), TAIL))
            context.return_value.wrap_socket.side_effect = ssl.SSLCertVerificationError()
            self.assertFalse(routes.healthy(config(), TAIL))

    def test_discovery_includes_healthy_self_addresses_only(self):
        with (patch.object(routes, 'read_json', side_effect=[[], status(), serve()] * 2),
              patch.object(routes, 'healthy', side_effect=[True, False, False, False])):
            self.assertEqual(routes.discover(config()), ({}, [TAIL]))
            with self.assertRaises(ValueError):
                routes.discover(config())

    def test_published_inventory_can_be_read_across_atomic_replacement(self):
        with tempfile.TemporaryDirectory() as folder:
            path = Path(folder) / 'routes.json'
            routes.publish(config(), [LAN], path)
            with path.open() as previous, patch.object(routes.time, 'time', return_value=12345.8):
                routes.publish(config(), [LAN, TAIL, 'fd7a:115c:a1e0::1'], path)
                self.assertEqual(json.load(previous)['addresses'], [LAN + ':9446'])
            self.assertEqual(path.stat().st_mode & 0o777, 0o644)
            self.assertEqual(json.loads(path.read_text()), {
                'origin': 'https://' + KEY, 'updated': 12345,
                'addresses': [LAN + ':9446', TAIL + ':9446', '[fd7a:115c:a1e0::1]:9446'],
            })


def hello(host):
    output = ssl.MemoryBIO()
    client = ssl.create_default_context().wrap_bio(ssl.MemoryBIO(), output, server_hostname=host)
    try:
        client.do_handshake()
    except ssl.SSLWantReadError:
        return output.read()
    raise AssertionError('Expected TLS handshake to need server input')


def writer(peer=PEER):
    stream = Mock()
    stream.get_extra_info.return_value = (peer, 37000)
    stream.is_closing.side_effect = lambda: stream.close.called
    stream.drain = AsyncMock()
    return stream


class Relay(unittest.IsolatedAsyncioTestCase):
    async def test_non_tls_missing_and_alternate_sni_never_connect(self):
        for data in (b'GET / HTTP/1.1\r\n\r\n', hello(None), hello('other.example.ts.net'), hello(HOST)[:12]):
            reader, client = asyncio.StreamReader(), writer()
            reader.feed_data(data)
            reader.feed_eof()
            with patch.object(asyncio, 'open_connection') as connect:
                await routes.relay(config(), TAIL, reader, client)
                connect.assert_not_called()
                client.close.assert_called_once()

    async def test_fragmented_hello_and_payload_are_forwarded_unmodified_both_ways(self):
        reader, client, response, upstream = asyncio.StreamReader(), writer(), asyncio.StreamReader(), writer()
        data = hello(HOST)
        reader.feed_data(data[:24])
        async def send_rest():
            await asyncio.sleep(0)
            reader.feed_data(data[24:])
            await connected.wait()
            reader.feed_data(b'opaque bytes')
            response.feed_data(b'opaque reply')
            await sent.wait()
            response.feed_eof()
        connected, sent = asyncio.Event(), asyncio.Event()
        upstream.write.side_effect = lambda block: (sent if block == b'opaque bytes' else connected).set()
        with patch.object(asyncio, 'open_connection', return_value=(response, upstream)) as connect:
            async with asyncio.timeout(2):
                await asyncio.gather(routes.relay(config(), TAIL, reader, client), send_rest())
            connect.assert_awaited_once_with(TAIL, 9446, local_addr=(TAIL, 0))
        self.assertEqual(b''.join(c.args[0] for c in upstream.write.call_args_list), data + b'opaque bytes')
        client.write.assert_called_once_with(b'opaque reply')
        client.close.assert_called_once()
        upstream.close.assert_called_once()

    @unittest.skipUnless(shutil.which('openssl'), 'Needs openssl for a disposable test certificate')
    async def test_real_tls_session_over_socket_pairs(self):
        with tempfile.TemporaryDirectory() as folder:
            cert, key = Path(folder) / 'cert.pem', Path(folder) / 'key.pem'
            subprocess.run(['openssl', 'req', '-x509', '-newkey', 'ec', '-pkeyopt',
                            'ec_paramgen_curve:P-256', '-nodes', '-days', '1', '-subj',
                            f'/CN={HOST}', '-addext', f'subjectAltName=DNS:{HOST}',
                            '-keyout', key, '-out', cert], check=True, capture_output=True)
            server = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
            server.load_cert_chain(cert, key)
            client = ssl.create_default_context(cafile=cert)

        desktop, downstream = socket.socketpair()
        upstream, serve_socket = socket.socketpair()
        desktop.settimeout(3)
        serve_socket.settimeout(3)

        def request():
            with client.wrap_socket(desktop, server_hostname=HOST) as tls:
                tls.sendall(b'chat')
                self.assertEqual(tls.recv(64), b'response')

        def respond():
            with server.wrap_socket(serve_socket, server_side=True) as tls:
                self.assertEqual(tls.recv(64), b'chat')
                tls.sendall(b'response')

        reader, stream = await asyncio.open_connection(sock=downstream)
        backend = await asyncio.open_connection(sock=upstream)
        with patch.object(asyncio, 'open_connection', return_value=backend):
            async with asyncio.timeout(5):
                await asyncio.gather(routes.relay(config(), TAIL, reader, stream),
                                     asyncio.to_thread(request), asyncio.to_thread(respond))

    async def test_socket_is_bound_to_specific_interface_and_ip(self):
        with (patch.object(socket, 'socket') as create, patch.object(asyncio, 'start_server') as start):
            await routes.listen(LAN, 'enp3s0', 9446, Mock())
            sock = create.return_value
            sock.setsockopt.assert_any_call(socket.SOL_SOCKET, socket.SO_BINDTODEVICE, b'enp3s0\0')
            sock.bind.assert_called_once_with((LAN, 9446))
            start.assert_awaited_once()
            sock.setsockopt.side_effect = PermissionError()
            with self.assertRaises(PermissionError):
                await routes.listen(LAN, 'enp3s0', 9446, Mock())
            start.assert_awaited_once()
            sock.close.assert_called_once()

    async def test_source_limit_rebind_and_revocation_on_bad_status(self):
        gateway = routes.Gateway(config())
        key = (LAN, 'enp3s0')
        listener = MagicMock()
        with (patch.object(routes, 'listen', return_value=listener) as listen,
              patch.object(routes, 'publish') as publish, patch.object(routes, 'MAX_CLIENTS', 1)):
            await gateway.refresh(dict([key]), [TAIL])
            await gateway.refresh(dict([key]), [TAIL])
            listen.assert_awaited_once()
            publish.assert_called_with(gateway.config, [LAN, TAIL])
            wrong, first, extra = writer('192.168.50.13'), writer(), writer()
            gateway.accept(key, asyncio.StreamReader(), wrong)
            gateway.accept(key, asyncio.StreamReader(), first)
            gateway.accept(key, asyncio.StreamReader(), extra)
            wrong.close.assert_called_once()
            first.close.assert_not_called()
            extra.close.assert_called_once()
            with (patch.object(routes, 'discover', side_effect=ValueError()),
                  patch.object(routes, 'INVENTORY') as path, self.assertLogs(level='WARNING')):
                await gateway.update()
                path.unlink.assert_called_once_with(missing_ok=True)
            await asyncio.gather(*gateway.clients, return_exceptions=True)
            listener.close.assert_called_once()
            first.close.assert_called_once()
            self.assertFalse(gateway.listeners)
            self.assertFalse(gateway.clients)

    async def test_only_successful_binds_published_and_removed_interfaces_close(self):
        gateway = routes.Gateway(config())
        listener = Mock()
        with (patch.object(routes, 'listen', side_effect=[OSError(), listener]),
              patch.object(routes, 'publish') as publish, self.assertLogs(level='WARNING')):
            await gateway.refresh({'10.1.1.1': 'eth0', LAN: 'enp3s0'}, [TAIL])
            publish.assert_called_with(gateway.config, [LAN, TAIL])
            await gateway.refresh({}, [TAIL])
            listener.close.assert_called_once()
            publish.assert_called_with(gateway.config, [TAIL])


if __name__ == '__main__':
    unittest.main()
