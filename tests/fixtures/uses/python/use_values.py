from __future__ import annotations
from dataclasses import replace
from functools import partial
from operator import methodcaller
from threading import Thread
from typing import TYPE_CHECKING, cast, get_type_hints
from pkg.core import AppError, Base, Color, Item, Point, Row, Saver, counter, deco, opened, pick, total  # =AppError =Base =Color =Item =deco =opened =pick =total =counter
import pkg.core as pc
if TYPE_CHECKING:
    from pkg.core import Item as Thing  # =Item

half = partial(total, rate=1)  # =total =rate
later(total, rate=1)  # =total ~rate
Thread(target=total, args=([1],), kwargs={"rate": 1})  # =total =rate
table = {"t": total}  # =total
table["t"]([1])
total([1], rate=2)  # =total =rate
total([1], **{"rate": 2})  # =total =rate
(lambda f=total: f([1]))()  # =total
[total([n]) for n in range(2)]  # =total
print(f"{total([1])} {total([2])!r}")  # =total


@deco  # =deco
def f(a: Item, b: "Item" = Item(1)) -> "list[Item]":  # =Item
    return [a, b]


def later(job, *given, **options):
    return job(*given, **options)


def queue(pool, job):
    return pool.submit(job, urgency=1)  # ~submit ~urgency


def g(a: "Thing") -> Thing:  # @Item
    return a


cast("Item", 1)  # =Item
cast(Item, 1)  # =Item
isinstance(1, (Item, Base))  # =Item =Base

it = Item(price=3)  # =Item =price
it.price += 1  # =price
it.cost(count=2)  # =cost
replace(it, price=4).price  # =price
Item.cost(it)  # =cost =Item
it.label  # =label +Sale.label
Item.free().cost()  # =Item =free =cost
Item.parse("1").price  # =Item =parse =price
[i.cost() for i in f(it)]  # ~cost
with Item(1) as held:  # =Item
    held.cost()  # =cost
with opened() as one:  # =opened
    one.cost()  # =cost
m = it.cost  # =cost
m()
getattr(it, "cost")()  # =cost
methodcaller("cost")(it)  # ~cost

match it:
    case Item(price=p):  # =Item =price
        print(p)
    case pc.Sale(price=1, tags=[Item(price=q)]):  # =Item =price
        pass
    case Child(shared=s) | Base(shared=s):  # =Base =Child.shared =shared
        pass
match Color.RED:  # =Color =RED
    case Color.RED:  # =Color =RED
        pass
Color["RED"]  # =Color ?RED

pt = Point(x=1, y=2)  # =x
pt.x  # =x
pt._replace(x=3)  # =x
row: Row = {"amount": 1}  # ?amount
row["amount"]  # ?amount

try:
    raise AppError  # =AppError
except (AppError, ValueError) as e:  # =AppError
    pass

pick(1)  # =pick
pick(chosen="a")  # =pick =chosen
counter  # =counter
pc.counter = 5  # =counter


def untyped(thing):
    return thing.cost()  # ~cost


def made(**given):
    return Item(**given)  # =Item


made(price=3)  # ~price


def maybe(thing: Item | None):  # =Item
    return thing.cost() if thing else 0  # =cost


def generic[T: Item](thing: T) -> T:  # =Item
    thing.cost()  # =cost
    return thing


class Child(Base):  # =Base <Base
    shared = 2  # !Child.shared +shared

    def step(self, by: int = 0) -> int:  # !Child.step +step <step !Child.by +by
        return super().step() + Base.step(self)  # =step =Base +Child.step


class Aliased(pc.Base):  # =Base <Base
    def go(self):
        return self.run() + self.shared  # =run =shared +Child.shared


Child().run()  # =run
Child().step()  # =Child.step +step
b: Base = Child()  # =Base
b.step()  # =Child.step +step


class Disk:
    def save(self) -> int:  # !Disk.save
        return 1


def store(s: Saver) -> int:
    return s.save()  # =save


store(Disk())
Disk().save()  # =Disk.save
