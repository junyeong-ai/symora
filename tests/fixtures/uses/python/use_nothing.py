from dataclasses import replace


def untyped(thing):
    return thing.cost()  # ?cost


def changed(thing):
    return replace(thing, price=2)  # ?price
