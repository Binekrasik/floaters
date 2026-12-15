#!/usr/bin/env python3
"""Check Prism's initial content geometry and first-click input in an isolated Cage display."""
import argparse
import importlib.util
import json
from pathlib import Path
import re
import shutil
import sys
import tempfile


def client_geometry(log, title):
    text = log.read_text()
    titles = list(re.finditer(r'xdg_toplevel#(\d+)\.set_title\("([^"]*)"\)', text))
    toplevel = next(match[1] for match in reversed(titles)
                    if match[2] == title and f'xdg_toplevel#{match[1]}.destroy()' not in text[match.end():])
    creation = list(re.finditer(
        rf'xdg_surface#(\d+)\.get_toplevel\(new id xdg_toplevel#{toplevel}\)', text))[-1]
    geometries = re.findall(
        rf'xdg_surface#{creation[1]}\.set_window_geometry\((-?\d+), (-?\d+), (\d+), (\d+)\)',
        text[creation.end():])
    return list(map(int, geometries[-1]))


def check_geometry(session, log, name):
    session.capture(name)
    window = session.window()
    client = client_geometry(log, window['title'])
    assert window['geometry'][2:] == [client[2], client[3] + 34], (window, client)
    print(json.dumps(dict(stage=name, client=client, window=window['geometry'])), flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--artifacts', type=Path)
    parser.add_argument('--release', action='store_true')
    parser.add_argument('--shell', action='store_true')
    args = parser.parse_args()
    for tool in ['cage', 'grim', 'prismlauncher']:
        if not shutil.which(tool):
            parser.error(f'{tool} is required')
    repository = Path(__file__).resolve().parent.parent
    spec = importlib.util.spec_from_file_location('visual_smoke', repository / 'scripts/visual-smoke.py')
    smoke = importlib.util.module_from_spec(spec)
    sys.dont_write_bytecode = True
    spec.loader.exec_module(smoke)
    artifacts = args.artifacts or Path(tempfile.mkdtemp(prefix='floaters-prism-'))
    artifacts.mkdir(parents=True, exist_ok=True)
    session = smoke.Session(repository, artifacts)
    profile = 'release' if args.release else 'debug'
    try:
        environment = dict(WLR_BACKENDS='headless', WLR_RENDERER='vulkan', WLR_HEADLESS_OUTPUTS='1')
        nodes = sorted(Path('/dev/dri').glob('renderD*'))
        if nodes:
            environment['WLR_RENDER_DRM_DEVICE'] = str(nodes[0])
        session.launch('compositor', ['cage', '--', str(repository / 'target' / profile / 'floaters'),
                       '--wayland', '--no-xwayland', '--socket', 'wayland-floaters-test', '--test-input',
                       *(['--shell'] if args.shell else [])], environment)
        session.wait_for(lambda: session.snapshot(), 'compositor IPC')
        if args.shell:
            session.wait_for(lambda: session.layer('floaters-taskbar'), 'taskbar reservation')
        prism = artifacts / 'prism'
        prism.mkdir()
        (prism / 'prismlauncher.cfg').write_text(
            '[General]\nConfigVersion=1.3\nLanguage=en_US\nIgnoreJavaWizard=true\n'
            'ApplicationTheme=system\nIconTheme=pe_colored\nAutomaticJavaDownload=true\n'
            'AutomaticJavaSwitch=true\nUserAskedAboutAutomaticJavaDownload=true\n')
        session.launch('prism', ['prismlauncher', '--dir', str(prism)], dict(
            WAYLAND_DEBUG='client', QT_QPA_PLATFORM='wayland', LC_ALL='C',
            XDG_CONFIG_HOME=str(artifacts / 'config'), XDG_CACHE_HOME=str(artifacts / 'cache'),
            XDG_DATA_HOME=str(artifacts / 'data')))
        window = session.wait_for(lambda: next(iter(session.snapshot()['windows']), None), 'Prism setup')
        session.window_id = window['id']
        log = artifacts / 'prism.log'
        check_geometry(session, log, 'setup-before-input')
        x, y, width, height = session.window()['geometry']
        # A fresh account-free profile ends its setup wizard with the Finish button at the bottom right.
        session.click(x + width - 52, y + height - 25)
        session.wait_for(lambda: all(window['id'] != session.window_id
                                    for window in session.snapshot()['windows']), 'first-click Finish input')
        session.wait_for(lambda: any('Quick Setup' not in window['title']
                                    for window in session.snapshot()['windows']), 'Prism main window')
        # Prism warns about its temporary test directory in a modal dialog.
        session.wait_for(lambda: len(session.snapshot()['windows']) == 2, 'temporary-directory warning')
        session.combination(28)
        session.wait_for(lambda: len(session.snapshot()['windows']) == 1, 'warning dismissal')
        session.window_id = session.snapshot()['windows'][0]['id']
        check_geometry(session, log, 'main-before-pointer-input')
        x, y, _, _ = session.window()['geometry']
        session.click(x + 50, y + 55)
        session.wait_for(lambda: any('New Instance' in window['title']
                                    for window in session.snapshot()['windows']), 'main toolbar click')
        dialog = next(window for window in session.snapshot()['windows'] if 'New Instance' in window['title'])
        session.window_id = dialog['id']
        check_geometry(session, log, 'new-instance-dialog')
        (artifacts / 'snapshot.json').write_text(json.dumps(session.snapshot(), indent=2))
        for path in artifacts.glob('*.log'):
            assert not re.search(r'Validation Error|VUID-|panicked at', path.read_text()), path
        print(f'PASS: {artifacts}', flush=True)
    finally:
        session.close()


if __name__ == '__main__':
    main()
