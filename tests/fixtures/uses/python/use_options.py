from typing import TypedDict, Unpack
from pkg.core import Item  # =Item


class Options(TypedDict):
    price: int  # -price


def made(**given: Unpack[Options]) -> Item:  # =Item
    return Item(**given)  # =Item


made(price=3)  # ~price
