#!/usr/bin/env python3
"""A counter that other plugins and `bmux plugin invoke` call, and an operation
that switches a tab: a process plugin written with `bmux_plugin`
(`packages/plugin-ui-python`). The other modules here are generated from BPDL
(README.md)."""

import pathlib
import sys

# The SDK next to this file (an installed plugin ships it), or the one in the
# bmux repository this example lives in.
_HERE = pathlib.Path(__file__).resolve().parent
if not (_HERE / "bmux_plugin").is_dir():
    sys.path.insert(0, str(_HERE.parents[1] / "packages" / "plugin-ui-python"))

import counter_commands  # noqa: E402
import counter_state  # noqa: E402
import goto_commands  # noqa: E402
import tabs_commands  # noqa: E402
from bmux_plugin import Failed, HostError, Plugin  # noqa: E402


class Counter(counter_commands.Service):
    # Handlers run one at a time, except while they wait for the host. So the
    # value here changes at once, and storage follows.
    value = 0

    def incr(self, call, by):
        self.value = value = self.value + by
        call.storage.set("count", b"%d" % value)
        return value

    def count(self, call, to):
        while self.value < to:
            yield self.incr(call, 1)
        return self.value


class CounterState(counter_state.Service):
    def get(self, call):
        return counter.value


class Goto(goto_commands.Service):
    def goto_tab(self, call, target):
        try:
            tabs_commands.Client(call).switch_tab(target)
        except Failed as failed:
            if isinstance(failed.error, tabs_commands.TabErrorNotFound):
                raise Failed(goto_commands.GotoErrorUnknown(target=target)) from None
            raise Failed(goto_commands.GotoErrorFailed(reason=str(failed.error))) from None
        except HostError as error:
            raise Failed(goto_commands.GotoErrorFailed(reason=str(error))) from None
        before = call.storage.get("target")
        call.storage.set("target", target.encode())
        call.log(f"switched to {target}")
        return None if before is None else before.decode()


plugin = Plugin()
counter = Counter()


@plugin.on_activate
def activate(call):
    counter.value = int(call.storage.get("count") or 0)
    call.log(f"the counter starts at {counter.value}")


@plugin.on_deactivate
def deactivate(call):
    # Two changes at once may be stored in either order.
    call.storage.set("count", b"%d" % counter.value)


if __name__ == "__main__":
    plugin.provide(counter)
    plugin.provide(CounterState())
    plugin.provide(Goto())
    plugin.run()
