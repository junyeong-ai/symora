from __future__ import annotations
import enum
import sys
from contextlib import contextmanager
from dataclasses import dataclass, field, replace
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
    __match_args__ = ("price",)  # +price
    price: int  # !price
    tags: list[str] = field(default_factory=list)

    def cost(self, count: int = 1) -> int:  # !cost
        return self.price * count  # =price

    @property
    def label(self) -> str:  # !label +Sale.label
        return f"{self.price}"  # =price

    @classmethod
    def free(cls) -> Item:  # !free =Item
        return cls(price=0)  # =price

    @staticmethod
    def parse(text: str) -> Item:  # !parse =Item
        return Item(int(text))  # =Item

    def half(self) -> Item:  # =Item
        return replace(self, price=self.price // 2)  # =price

    def __enter__(self) -> Item:  # =Item
        return self

    def __exit__(self, *a) -> None: ...


class Sale(Item):  # =Item
    rate = 1  # -rate

    @property
    def label(self) -> str:  # !Sale.label +label
        return super().label  # =label +Sale.label


def make() -> Item:  # !make =Item
    return Item(1)  # =Item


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
        return self.step(by=1)  # =step +Child.step =by +Child.by

    def step(self, by: int = 0) -> int:  # !step +Child.step !by +Child.by
        return self.shared + by  # =shared +Child.shared =by +Child.by


class Saver(Protocol):
    def save(self) -> int: ...  # !save


@contextmanager
def opened() -> Iterator[Item]:  # !opened =Item
    yield Item(1)  # =Item


class AppError(Exception): ...  # !AppError


def deco(fn):  # !deco
    return fn


@overload
def pick(chosen: int) -> int: ...  # !pick !chosen
@overload
def pick(chosen: str) -> str: ...  # !pick !chosen
def pick(chosen):  # !pick !chosen
    return chosen  # =chosen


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


class Pool:
    def submit(self, job, urgency=0):  # !submit !urgency
        return job


class Meter:
    def __init__(self):
        self.level = 0  # !level +Dial.level

    def rise(self) -> int:
        self.level += 1  # =level +Dial.level
        return self.level  # =level +Dial.level


class Gauge(Meter):
    def __init__(self):
        self.level, self.scale = 5, 1  # =level +Dial.level <level

    def fall(self) -> int:
        return self.level - 1  # =level +Dial.level


class Dial(Gauge):
    level = 7  # !Dial.level +level <level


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
