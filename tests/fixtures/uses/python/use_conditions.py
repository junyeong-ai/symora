import sys
import pkg.core as pc
from pkg.core import Item, Meter, slot, total  # =Item =slot =total

slot()  # =slot
Meter().level  # =level


def of_system(it: Item) -> int:  # =Item
    if sys.platform == "win32":
        it.price = pc.total([1])  # =price =total
        return it.cost()  # =cost
    return it.price  # =price


def of_version(it: Item) -> int:  # =Item
    if sys.version_info < (3, 9):
        Item(price=pc.total([1]))  # =Item ~price ~total
        return it.cost()  # ~cost
    return total([it.price])  # =total =price
