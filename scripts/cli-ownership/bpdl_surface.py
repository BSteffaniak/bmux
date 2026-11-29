"""CLI surface of each workspace plugin, read from its BPDL package.

Plugin manifests are generated from BPDL, so the ownership audit reads the
`cli-command` and `cli-shared-namespace` declarations directly (no Cargo
invocation). Each result has the manifest keys the audit inspects: `id`,
`commands` (`name`, `path`, `aliases`, `expose_in_cli`), `owns_namespaces`
and `owns_paths`, derived exactly as `bmux_plugin_schema::manifest` does.
"""
from pathlib import Path
import re

TOKEN = re.compile(r'"(?:\\.|[^"\\])*"|//[^\n]*|[A-Za-z_][\w-]*|\d+|\S')


def tokens(text):
    return [t for t in TOKEN.findall(text) if not t.startswith('//')]


def parse(text):
    toks = tokens(text)
    plugin_id = None
    commands, shared = [], []
    i = 0
    while i < len(toks):
        tok = toks[i]
        if tok == 'plugin' and plugin_id is None:
            j = i + 1
            parts = []
            while toks[j] != 'version':
                parts.append(toks[j])
                j += 1
            plugin_id = ''.join(parts)
            i = j
        elif tok == 'cli-shared-namespace':
            shared.append(toks[i + 1])
            i += 2
            continue
        elif tok == 'cli-command':
            command = {'name': toks[i + 1], 'path': [], 'aliases': [], 'expose_in_cli': True}
            i += 3  # name, summary
            if toks[i] == '{':
                depth = 0
                statement = []
                while True:
                    t = toks[i]
                    if t == '{':
                        depth += 1
                    elif t == '}':
                        depth -= 1
                        if depth == 0:
                            break
                    elif depth == 1 and t == ';':
                        if statement[:1] == ['path']:
                            command['path'] = statement[1:]
                        elif statement[:1] == ['alias']:
                            command['aliases'].append(statement[1:])
                        elif statement == ['hidden']:
                            command['expose_in_cli'] = False
                        statement = []
                    elif depth == 1:
                        statement.append(t)
                    i += 1
            command['claims'] = command['expose_in_cli'] or bool(command['path'])
            command['path'] = command['path'] or [command['name']]
            commands.append(command)
        i += 1
    namespaces, paths = set(), []
    for command in commands:
        if not command.pop('claims'):
            continue
        for path in [command['path'], *command['aliases']]:
            if path[0] in shared:
                if path not in paths:
                    paths.append(path)
            else:
                namespaces.add(path[0])
    return {'id': plugin_id, 'commands': commands,
            'owns_namespaces': sorted(namespaces), 'owns_paths': sorted(paths)}


def plugin_bpdl(root, folder):
    """The BPDL file declaring the component of the plugin crate `folder`."""
    for candidate in (folder, folder.with_name(folder.name + '-api')):
        for path in sorted(candidate.glob('bpdl/*.bpdl')):
            if re.search(r'^component\s*\{', path.read_text(), re.M):
                return path
    return None


def manifests(root, read=lambda path: path.read_text()):
    """`(bpdl path, manifest)` for every plugin implementation crate."""
    out = []
    for folder in sorted((root / 'plugins').glob('*-plugin')):
        path = plugin_bpdl(root, folder)
        if path is not None:
            out.append((path, parse(read(path))))
    return out
