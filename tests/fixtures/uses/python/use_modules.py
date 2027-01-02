import importlib
import pkg
import pkg.core
import pkg.core as pc
from pkg import core, engine
from pkg import grand_total  # @total
from pkg import total as again  # =total
import pkg as root

pkg.total([1])  # =total
pkg.grand_total([1])  # @total
pkg.core.total([1])  # =total
pc.total([1])  # =total
core.total([1])  # =total
engine.total([1])  # =total
root.grand_total([1])  # @total
grand_total([1])  # @total
again([1])  # @total
importlib.import_module("pkg.core").total([1])  # =total
getattr(pc, "total")([1])  # =total
kinds = {"total": 1}  # ?total
prices = dict(price=1)  # -price
prices.update(price=2)  # -price
"{price}".format(price=3)  # -price


def local():
    from pkg.core import total as inside  # =total
    return inside([1])  # @total


try:
    from pkg.core import total as maybe  # =total
except ImportError:
    maybe = None  # @total
maybe and maybe([1])  # @total
