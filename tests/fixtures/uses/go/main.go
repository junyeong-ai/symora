package main

import (
	"fmt"

	"ex.com/x/core"
	. "ex.com/x/core"
	eng "ex.com/x/core"
)

func use(s core.Saver) int { // =Saver
	return s.Save() // =Save =Item.Save
}

func main() { // >Total
	core.Total(nil) // =Total
	eng.Total(nil) // =Total
	Total(nil) // =Total
	f := core.Total // =Total
	f(nil)
	it := core.Item{Price: 1, Tag: "a"} // =Item =Price
	it.Price++ // =Price
	g := it.Cost // =Cost
	h := (*core.Item).Cost // =Item =Cost
	g()
	h(&it)
	use(&it)
	c := core.Child{Base: core.Base{Shared: 1}, Item: &it} // =Child =Base =Shared +Item
	c.Run() // =Run
	c.Base.Run() // +Base =Run
	_ = c.Shared // =Shared
	_ = c.Price // =Price
	c.Cost() // =Cost
	var s core.Saver = c // =Saver
	s.Save() // =Save =Item.Save
	switch v := s.(type) {
	case *core.Item: // =Item
		v.Cost() // =Cost
	}
	var k core.Kind = core.Red // =Kind =Red
	core.Sum(1, 2) // =Sum
	core.Sum[int](1) // =Sum
	core.Counter += core.Limit // =Counter =Limit
	var hd core.Handler = func(a int) int { return a } // =Handler
	hd(core.Exposed()) // =Exposed
	fmt.Println(it, k)
	platform()
}
