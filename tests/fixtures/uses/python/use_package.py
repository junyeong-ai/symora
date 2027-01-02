from functools import partial
import pkg

half = partial(pkg.Item, price=1)  # =Item =price


def untyped(thing):
    return thing.cost() + pkg.total([1])  # ~cost =total
