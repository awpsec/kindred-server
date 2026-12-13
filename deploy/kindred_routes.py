"""Optional Linux TLS passthrough for a dedicated Kindred Tailscale Serve port."""
import asyncio
import http.client
import ipaddress
import json
import logging
import os
from pathlib import Path
import re
import signal
import socket
import ssl
import subprocess
import tempfile
import time
from urllib.parse import urlsplit
from uuid import UUID

INVENTORY = Path('/run/kindred-routes/routes.json')
LAN = tuple(map(ipaddress.ip_network, ('10.0.0.0/8', '172.16.0.0/12', '192.168.0.0/16', 'fc00::/7')))
TAILNET = tuple(map(ipaddress.ip_network, ('100.64.0.0/10', 'fd7a:115c:a1e0::/48')))
MAX_CLIENTS = 64
MAX_TARGETS = 16


class Config:
    def __init__(self, origin, backend_port, interfaces, allowed_sources):
        url = urlsplit(origin)
        self.host, self.port = url.hostname, url.port
        if (not self.host or not re.fullmatch(r'([a-z0-9-]+\.)+ts\.net', self.host)
                or not self.port or self.port < 1024 or origin != f'https://{self.host}:{self.port}'):
            raise ValueError('Use the exact HTTPS Serve origin with a dedicated port above 1023')
        if type(backend_port) is not int or not 1 <= backend_port <= 65535:
            raise ValueError('Invalid backend port')
        self.origin = origin
        self.proxy = f'http://127.0.0.1:{backend_port}'
        if (not isinstance(interfaces, list) or not interfaces or
                any(not re.fullmatch(r'[A-Za-z0-9_.-]{1,15}', name) for name in interfaces)):
            raise ValueError('Specify trusted LAN interface names')
        self.interfaces = set(interfaces)
        if not isinstance(allowed_sources, list) or not allowed_sources:
            raise ValueError('Specify trusted client networks')
        self.sources = []
        for source in allowed_sources:
            if not isinstance(source, str) or '/' not in source:
                raise ValueError('Specify client networks as CIDRs')
            network = ipaddress.ip_network(source)
            if (not any(network.version == net.version and network.subnet_of(net) for net in LAN)
                    or any(network.overlaps(net) for net in TAILNET)):
                raise ValueError('Use only private LAN client networks')
            self.sources.append(network)


def lan_bindings(config, links):
    found = {}
    for link in links:
        name = link['ifname']
        if name not in config.interfaces or link.get('operstate') in ('DOWN', 'LOWERLAYERDOWN'):
            continue
        for entry in link.get('addr_info', []):
            if (entry.get('scope', 'global') != 'global'
                    or any(entry.get(flag) for flag in ('temporary', 'tentative', 'deprecated', 'dadfailed'))):
                continue
            ip = ipaddress.ip_address(entry['local'])
            if (any(ip in net for net in LAN) and not any(ip in net for net in TAILNET)
                    and any(net.version == ip.version for net in config.sources)):
                found.setdefault(str(ip), name)
    return found


def serve_addresses(config, status, serve):
    """Only a dedicated HTTPS root may be relayed. Reject ambiguous overrides."""
    node = status['Self']
    if (status['BackendState'] != 'Running' or node.get('Online') is not True
            or node['DNSName'].removesuffix('.').lower() != config.host):
        raise ValueError('Tailscale identity unavailable')
    port = str(config.port)
    hostport = f'{config.host}:{port}'

    def on_port(items):
        return {key for key in items if key.endswith(':' + port)}

    if (serve['TCP'].get(port) != {'HTTPS': True} or on_port(serve['Web']) != {hostport}
            or any(serve['AllowFunnel'][k] for k in on_port(serve.get('AllowFunnel', {})))):
        raise ValueError('A dedicated private HTTPS Serve port is required')
    web = serve['Web'][hostport]
    if web not in ({'Handlers': {'/': {'Proxy': url}}} for url in (config.proxy, config.proxy + '/')):
        raise ValueError('Serve must proxy only the Kindred loopback root')
    for group in ('Foreground', 'Services'):
        for other in serve.get(group, {}).values():
            if (port in other.get('TCP', {}) or on_port(other.get('Web', {}))
                    or on_port(other.get('AllowFunnel', {}))):
                raise ValueError('Overlapping Serve configuration')
    ips = [ipaddress.ip_address(ip) for ip in node['TailscaleIPs']]
    return list(dict.fromkeys(str(ip) for ip in ips if any(ip in net for net in TAILNET)))[:MAX_TARGETS]


def read_json(*args):
    result = subprocess.run(args, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                            timeout=3, check=True)
    return json.loads(result.stdout)


def healthy(config, ip):
    # Pin the connection to a local Self address, including the source address.
    # Validate the certificate for the original hostname. No redirects or proxies.
    try:
        with socket.create_connection((ip, config.port), 3, source_address=(ip, 0)) as sock:
            with ssl.create_default_context().wrap_socket(sock, server_hostname=config.host) as tls:
                tls.sendall((f'GET /health HTTP/1.1\r\nHost: {config.host}:{config.port}\r\n'
                             'Connection: close\r\n\r\n').encode('ascii'))
                with http.client.HTTPResponse(tls) as reply:
                    reply.begin()
                    return (reply.status == 200 and UUID(reply.getheader('x-kindred-server-id', '')).version == 4
                            and json.loads(reply.read(4096)) == {'status': 'ok'})
    except (OSError, ValueError, http.client.HTTPException):
        return False


def discover(config):
    local = lan_bindings(config, read_json('ip', '-j', 'address', 'show', 'up'))
    targets = serve_addresses(config, read_json('tailscale', 'status', '--json', '--peers=false'),
                              read_json('tailscale', 'serve', 'status', '--json'))
    verified = [ip for ip in targets if healthy(config, ip)]
    if not verified:
        raise ValueError('No healthy Serve address')
    return local, verified


def publish(config, ips, path=INVENTORY):
    def endpoint(ip):
        return f'[{ip}]:{config.port}' if ':' in ip else f'{ip}:{config.port}'

    data = {'origin': config.origin, 'updated': int(time.time()), 'addresses': list(map(endpoint, ips))}
    with tempfile.NamedTemporaryFile(dir=path.parent, mode='w', delete=False) as temp:
        try:
            json.dump(data, temp)
            temp.flush()
            os.fchmod(temp.fileno(), 0o644)  # Readable in the server's read-only bind mount.
            os.replace(temp.name, path)
        finally:
            Path(temp.name).unlink(missing_ok=True)


async def client_hello(reader, host):
    # Let OpenSSL parse fragmented ClientHello records in a throwaway memory BIO.
    # Discard its alert. The original bytes pass to Serve only for the pinned SNI.
    matched = False

    def inspect(_, name, context):
        nonlocal matched
        matched = bool(name and name.lower() == host)
        return ssl.ALERT_DESCRIPTION_UNRECOGNIZED_NAME

    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.sni_callback = inspect
    incoming = ssl.MemoryBIO()
    parser = context.wrap_bio(incoming, ssl.MemoryBIO(), server_side=True)
    hello = bytearray()
    while len(hello) < 65536:
        block = await reader.read(min(4096, 65536 - len(hello)))
        if not block:
            break
        hello.extend(block)
        incoming.write(block)
        try:
            parser.do_handshake()
        except ssl.SSLWantReadError:
            continue
        except ssl.SSLError:
            if matched:
                return hello
        break
    raise ValueError('Missing or unexpected TLS hostname')


async def relay(config, target, reader, writer):
    async def copy(source, destination):
        while block := await source.read(65536):
            idle.reschedule(loop.time() + 300)
            destination.write(block)
            await destination.drain()

    loop = asyncio.get_running_loop()
    upstream = None
    pumps = []
    try:
        async with asyncio.timeout(5):
            hello = await client_hello(reader, config.host)
            response, upstream = await asyncio.open_connection(target, config.port, local_addr=(target, 0))
            upstream.write(hello)
            await upstream.drain()
        async with asyncio.timeout(300) as idle:
            pumps = [asyncio.create_task(copy(reader, upstream)), asyncio.create_task(copy(response, writer))]
            await asyncio.wait(pumps, return_when=asyncio.FIRST_COMPLETED)
    except (ValueError, OSError):
        pass
    finally:
        if not writer.is_closing():
            writer.close()
        if upstream:
            upstream.close()
        for task in pumps:
            task.cancel()
        await asyncio.gather(*pumps, return_exceptions=True)


async def listen(ip, interface, port, accept):
    family = socket.AF_INET6 if ':' in ip else socket.AF_INET
    sock = socket.socket(family, socket.SOCK_STREAM)
    try:
        sock.setsockopt(socket.SOL_SOCKET, socket.SO_BINDTODEVICE, interface.encode() + b'\0')
        sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        if family == socket.AF_INET6:
            sock.setsockopt(socket.IPPROTO_IPV6, socket.IPV6_V6ONLY, 1)
        sock.bind((ip, port))
        sock.setblocking(False)
        return await asyncio.start_server(accept, sock=sock, backlog=MAX_CLIENTS)
    except BaseException:
        sock.close()
        raise


class Gateway:
    def __init__(self, config):
        self.config = config
        self.listeners = {}
        self.clients = {}
        self.target = None

    def accept(self, key, reader, writer):
        peer = ipaddress.ip_address(writer.get_extra_info('peername')[0])
        if (key not in self.listeners or len(self.clients) >= MAX_CLIENTS
                or not any(peer in net for net in self.config.sources)):
            writer.close()
            return
        task = asyncio.create_task(relay(self.config, self.target, reader, writer))
        self.clients[task] = (key, writer)
        task.add_done_callback(self.clients.pop)

    def revoke(self, keep=()):
        for key in set(self.listeners) - set(keep):
            self.listeners.pop(key).close()
        for task, (key, writer) in self.clients.items():
            if key not in self.listeners:
                writer.close()
                task.cancel()

    async def update(self):
        try:
            local, verified = await asyncio.wait_for(asyncio.to_thread(discover, self.config), 15)
            await self.refresh(local, verified)
        except (OSError, ValueError, KeyError, TypeError, AttributeError, subprocess.SubprocessError) as exc:
            self.revoke()
            INVENTORY.unlink(missing_ok=True)
            logging.warning('LAN routes offline, check Serve, interfaces and health (%s)', type(exc).__name__)

    async def refresh(self, local, verified):
        desired = list(local.items())[:MAX_TARGETS - len(verified)]
        if self.target not in verified:
            self.revoke()
            self.target = verified[0]
        self.revoke(desired)
        for key in desired:
            if key in self.listeners:
                continue
            try:
                self.listeners[key] = await listen(*key, self.config.port,
                    lambda reader, writer, key=key: self.accept(key, reader, writer))
            except OSError as error:
                logging.warning('LAN listener unavailable on %s (%s)', key[1], error.strerror)
        publish(self.config, [ip for ip, _ in self.listeners] + verified)


async def main():
    for sig in (signal.SIGINT, signal.SIGTERM):
        asyncio.get_running_loop().add_signal_handler(sig, asyncio.current_task().cancel)
    INVENTORY.unlink(missing_ok=True)
    config = Config(**json.loads(Path('/etc/kindred-routes.json').read_text()))
    gateway = Gateway(config)
    try:
        while True:
            await gateway.update()
            await asyncio.sleep(10)
    except asyncio.CancelledError:
        pass
    finally:
        gateway.revoke()
        INVENTORY.unlink(missing_ok=True)


if __name__ == '__main__':
    asyncio.run(main())
