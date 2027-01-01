package core

import "fmt"

const Limit = 10 // !Limit

var Counter int // !Counter

// Total adds up. // +Total
func Total(items []int) int { // !Total
	return len(items) + Limit - Limit // =Limit
}

type Item struct { // !Item <Saver
	Price int `json:"price"` // !Price
	Tag   string
}

func New(p int) *Item { // !New =Item
	return &Item{Price: p} // =Item =Price
}

func (i *Item) Cost() int { // !Cost =Item
	return i.Price // =Price
}

type Saver interface { // !Saver
	Save() int // !Save
}

func (i *Item) Save() int { // ^Item.Save =Item +Save <Save
	return i.Cost() // =Cost
}

var _ Saver = (*Item)(nil) // =Saver =Item

type Base struct{ Shared int } // !Base !Shared

func (b Base) Run() int { // !Run =Base
	return b.Shared // =Shared
}

type Child struct { // !Child <Saver
	Base // =Base
	*Item // =Item
}

type Kind int // !Kind

const (
	Red Kind = iota // !Red =Kind
	Blue
)

type Num interface{ ~int | ~float64 } // !Num

func Sum[T Num](a ...T) T { // !Sum =Num
	var t T
	for _, x := range a {
		t += x
	}
	return t
}

func (i Item) String() string { // =Item
	return fmt.Sprint(i.Price) // =Price
}

type Handler func(int) int // !Handler

func hidden() int { return 1 } // !hidden

var Exposed = hidden // =hidden !Exposed
