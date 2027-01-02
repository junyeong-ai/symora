import sys
from pkg.core import total as extra, Item  # =total =Item

extra([9])  # @total
Item(2).cost()  # =Item =cost

if sys.version_info < (3, 9):
    Item(2).cost()  # =Item =cost

match Item(3):  # =Item
    case Item(price=9):  # =Item =price
        ...
