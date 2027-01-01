from __future__ import annotations
import enum
import sys
from contextlib import contextmanager
from dataclasses import dataclass, field
from typing import (
    Generic,
    Iterator,
    NamedTuple,
    NewType,
    Protocol,
    TypedDict,
    TypeVar,
    final,
    overload,
)

LIMIT = 10  # !LIMIT


def total(items, *, rate=0):  # !total !rate
    return sum(items) * (1 + rate) + LIMIT - LIMIT  # =LIMIT =rate


@dataclass
class Item:  # !Item
    price: int  # !price
    tags: list[str] = field(default_factory=list)

    def cost(self, count: int = 1) -> int:  # !cost
        return self.price * count  # =price

    @property
    def label(self) -> str:  # !label
        return f"{self.price}"  # =price

    @classmethod
    def free(cls) -> Item:  # !free =Item
        return cls(price=0)  # =price

    @staticmethod
    def parse(text: str) -> Item:  # !parse =Item
        return Item(int(text))  # =Item

    def __enter__(self) -> Item:  # =Item
        return self

    def __exit__(self, *a) -> None: ...


class Sale(Item):  # =Item
    rate = 1  # -rate


class Color(enum.Enum):  # !Color
    RED = 1  # !RED
    BLUE = 2


class Point(NamedTuple):
    x: int  # !x
    y: int


class Row(TypedDict):
    amount: int  # !amount


class Base:  # !Base
    shared = 1  # !shared +Child.shared

    def run(self) -> int:  # !run
        return self.step()  # =step +Child.step

    def step(self) -> int:  # !step +Child.step
        return self.shared  # =shared +Child.shared


class Saver(Protocol):
    def save(self) -> int: ...  # !save


@contextmanager
def opened() -> Iterator[Item]:  # !opened =Item
    yield Item(1)  # =Item


class AppError(Exception): ...  # !AppError


def deco(fn):  # !deco
    return fn


@overload
def pick(a: int) -> int: ...  # !pick
@overload
def pick(a: str) -> str: ...  # !pick
def pick(a):  # !pick
    return a


Rate = NewType(  # !Rate
    "Rate",  # +Rate
    int,
)
T = TypeVar("T")


class Crate(Generic[T]):
    def weigh(self) -> Rate:  # !weigh =Rate
        return Rate(1)  # =Rate


@final
class Box(Crate[T]):  # !Box
    filling: T  # !filling

    def unseal(self) -> T:  # !unseal
        return self.filling  # =filling

    @property
    def lid(self) -> int:  # !lid
        return 1


def boxed() -> Box[int]:  # !boxed =Box
    return Box()  # =Box


class Meter:
    def __init__(self):
        self.level = 0  # !level

    def rise(self) -> int:
        self.level += 1  # =level
        return self.level  # =level


if sys.platform == "win32":

    def slot() -> int:  # !slot
        return 1

else:

    def slot() -> int:  # !slot
        return 2


counter = 0  # !counter


def bump():
    global counter  # =counter
    counter += 1  # =counter
    return counter  # =counter


def outer():
    hits = 0  # !hits

    def inner():  # !inner
        nonlocal hits  # =hits
        hits += 1  # =hits

    inner()  # =inner
    return hits  # =hits
