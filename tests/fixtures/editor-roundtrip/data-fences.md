# Data fences

A fenced block in a data language renders as a table.

```csv
name,qty,"note, with comma"
pen,3,"line one
line two"
ink,-1.5,
```

```tsv
a	b	"c
1	2	3
```

```psv
left|right
x|1,234
```

```ssv header=false
eins;1
zwei;2
```

```CSV header=true
```

- In a list:

  ```csv
  - a,b
  1,2
  ```
