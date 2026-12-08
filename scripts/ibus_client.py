#!/usr/bin/env python3
"""Private-bus client used by check_ibus.py; requires PyGObject/IBus typelib."""
import time
import os
from pathlib import Path
import gi

gi.require_version('IBus', '1.0')
from gi.repository import Gio, GLib, IBus

IBus.init()
bus = IBus.Bus.new()
assert bus.is_connected(), 'private IBus connection failed'
assert 'waypinyin' in [e.get_name() for e in bus.list_engines()], 'engine XML not discovered'
context = bus.create_input_context('waypinyin-packaging-test')
assert context
committed, preedit, lookups = [], [], []
lookup_words, visibility = [], []
context.connect('commit-text', lambda _, text: committed.append(text.get_text()))
context.connect('update-preedit-text', lambda _, text, cursor, visible: preedit.append(text.get_text()))

def update_lookup(_, table, visible):
    count = table.get_number_of_candidates()
    lookups.append(count)
    lookup_words.append([table.get_candidate(i).get_text() for i in range(count)])
    visibility.append(visible)

context.connect('update-lookup-table', update_lookup)
context.set_capabilities(int(IBus.Capabilite.PREEDIT_TEXT | IBus.Capabilite.LOOKUP_TABLE | IBus.Capabilite.FOCUS | IBus.Capabilite.SURROUNDING_TEXT))
assert bus.set_global_engine('waypinyin'), 'cannot select private engine'
context.focus_in()
context.set_engine('waypinyin')
main = GLib.MainContext.default()
def pump():
    while main.pending():
        main.iteration(False)
for _ in range(100):
    pump()
    engine = context.get_engine()
    if engine and engine.get_name() == 'waypinyin':
        break
    time.sleep(0.05)
else:
    raise RuntimeError('private IBus did not start Waypinyin')
for key in 'nihao':
    assert context.process_key_event(ord(key), 0, 0), key
    pump()
assert context.process_key_event(IBus.KEY_space, 0, 0)
for _ in range(50):
    pump()
    if committed:
        break
    time.sleep(0.02)
assert committed == ['你好'], committed
assert any(preedit), 'no preedit signal'
assert any(lookups), 'no candidate signal'
# Exercise real IBus serialization and character offsets (emoji is one char).
# These values must not become learning records or speculative cache keys.
context.set_surrounding_text(IBus.Text.new_from_string('🙂我们想说'), 5, 5)
pump()
for key in 'nihao':
    assert context.process_key_event(ord(key), 0, 0)
    pump()
assert context.process_key_event(IBus.KEY_space, 0, 0)
pump()
assert committed[-1] == '你好', committed
if os.environ.get('WAYPINYIN_TEST_CONTEXT_RANKING')=='1':
    assert context.needs_surrounding_text(),'engine did not request surrounding text'
    context.set_surrounding_text(IBus.Text.new_from_string('我想去'),3,3)
    pump()
    for key in 'beijing':
        assert context.process_key_event(ord(key),0,0)
        pump()
    assert lookup_words[-1][0]=='北京',lookup_words[-1]
    context.set_surrounding_text(IBus.Text.new_from_string('照片的'),3,3)
    for _ in range(200):
        pump()
        if lookup_words[-1] and lookup_words[-1][0]=='背景':break
        time.sleep(.01)
    assert lookup_words[-1][0]=='背景','surrounding update did not publish the new candidate order'
    assert context.process_key_event(IBus.KEY_space,0,0)
    pump()
    assert committed[-1]=='背景',committed
    print('private IBus: 北京/背景 context reranking, immediate repaint and commit passed')
if os.environ.get('WAYPINYIN_TEST_PERSONAL_RANKING') == '1':
    raw = 'wogangxiaditieshiwufenzhonghoudao'
    wanted = '我刚下地铁十五分钟后到'
    context.set_surrounding_text(IBus.Text.new_from_string(''), 0, 0)
    pump()
    for attempt in range(3):
        assert context.process_key_event(ord('.'), 0, 0)
        pump()
        for key in raw:
            assert context.process_key_event(ord(key), 0, 0)
            pump()
        words = lookup_words[-1]
        index = words.index(wanted)
        if attempt == 0:
            assert index > 0, words
        if attempt == 2:
            assert index == 0, words
        assert context.process_key_event(ord('1') + index, 0, 0)
        pump()
        assert committed[-1] == wanted, committed[-1]
    print('private IBus: repeated sentence correction became the first candidate')

# GPaste fixture on the desktop session bus, separate from the IBus bus.
desktop = Gio.bus_get_sync(Gio.BusType.SESSION)
desktop.call_sync('org.freedesktop.DBus', '/org/freedesktop/DBus',
                  'org.freedesktop.DBus', 'RequestName',
                  GLib.Variant('(su)', ('org.gnome.GPaste', 0)), None,
                  Gio.DBusCallFlags.NONE, 1000, None)
gpaste = Gio.DBusNodeInfo.new_for_xml('''<node><interface name="org.gnome.GPaste3">
    <method name="GetHistory"><arg type="a(ssubas)" direction="out"/></method>
    </interface></node>''')
original = '  第一行\n第二行\t🙂  '
items = [('image', 'image', 3, False, []), ('password', 'secret', 4, False, []),
         ('large', 'x' * 65537, 1, False, []), ('first', original, 1, False, [])]
items += [(str(i), f'第{i}条', 1, False, []) for i in range(2, 8)]
requests = []

def get_history(_conn, _sender, _path, _iface, _method, _params, invocation):
    requests.append(invocation)

def reply_history():
    requests.pop(0).return_value(GLib.Variant('(a(ssubas))', (items,)))

def wait_for(condition, message):
    for _ in range(100):
        pump()
        if condition():
            return
        time.sleep(0.01)
    raise AssertionError(message)

def key(keyval, modifiers=0):
    handled = context.process_key_event(keyval, 0, modifiers)
    pump()
    return handled

registration = desktop.register_object('/org/gnome/GPaste', gpaste.interfaces[0],
                                       get_history, None, None)
history_modifier = int(IBus.ModifierType.CONTROL_MASK | IBus.ModifierType.MOD1_MASK)
assert not key(ord('v'), history_modifier), 'clipboard history is enabled by default'
assert not requests
config = Path(os.environ['XDG_CONFIG_HOME']) / 'waypinyin/config.toml'
config.parent.mkdir(parents=True, exist_ok=True)
config.write_text('clipboard_history = true\nclipboard_history_key = "h"\n')
assert not key(ord('v'), history_modifier), 'former shortcut was handled'
assert key(ord('h'), history_modifier), 'configured shortcut was not handled'
wait_for(lambda: requests, 'missing GPaste history request')
reply_history()
wait_for(lambda: visibility and visibility[-1], 'clipboard candidates did not appear')
assert lookup_words[-1] == ['  第一行↵第二行⇥🙂  ', '第2条', '第3条', '第4条', '第5条'], lookup_words[-1]
items.insert(0, ('new', '新复制的内容', 1, False, []))
assert key(ord('1'))
wait_for(lambda: committed[-1] == original, 'original text was not committed')
assert not visibility[-1]
assert not key(ord('v'), int(IBus.ModifierType.CONTROL_MASK)), 'ordinary paste was handled'

assert key(ord('h'), history_modifier)
wait_for(lambda: requests, 'missing second history request')
reply_history()
wait_for(lambda: visibility[-1], 'clipboard history did not reopen')
assert key(IBus.KEY_Page_Down)
assert lookup_words[-1] == ['第5条', '第6条', '第7条'], lookup_words[-1]
assert key(IBus.KEY_Down)
assert key(IBus.KEY_Return)
wait_for(lambda: committed[-1] == '第6条', 'highlighted text was not committed')

panel = IBus.PanelService.new(bus.get_connection())
assert bus.request_name(IBus.SERVICE_PANEL, 0) == 1
assert key(ord('h'), history_modifier)
wait_for(lambda: requests, 'missing history request before panel click')
reply_history()
wait_for(lambda: visibility[-1], 'clipboard history did not open before panel click')
panel.page_down()
wait_for(lambda: lookup_words[-1] == ['第5条', '第6条', '第7条'], 'panel did not change pages')
panel.candidate_clicked(2, 1, 0)
wait_for(lambda: committed[-1] == '第7条', 'panel click did not commit the displayed candidate')
bus.release_name(IBus.SERVICE_PANEL)
panel.destroy()

assert key(ord('h'), history_modifier)
wait_for(lambda: requests, 'missing history request before focus change')
context.focus_out()
pump()
reply_history()
context.focus_in()
pump()
assert key(ord('n'))
assert not key(ord('h'), history_modifier), 'history opened during composition'
assert key(IBus.KEY_Escape)
assert not requests
assert not visibility[-1], 'late reply reopened clipboard candidates'

assert key(ord('h'), history_modifier)
wait_for(lambda: requests, 'missing history request before private input')
reply_history()
wait_for(lambda: visibility[-1], 'clipboard history did not open before private input')
context.set_content_type(int(IBus.InputPurpose.PASSWORD), 0)
context.set_surrounding_text(IBus.Text.new_from_string('不应保留的私密内容'), 9, 9)
wait_for(lambda: not visibility[-1], 'clipboard history stayed visible in password input')
assert not key(ord('h'), history_modifier), 'clipboard history opened in password input'
assert not requests
desktop.unregister_object(registration)
context.set_content_type(int(IBus.InputPurpose.FREE_FORM), 0)
pump()
context.focus_out()
context.destroy()
print('private IBus: discovery, candidates, commits, Unicode surrounding text and private input passed')
print('private IBus: GPaste filtering, stable paging, keyboard and panel commits, focus and privacy passed')
