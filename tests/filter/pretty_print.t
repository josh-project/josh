  $ export TESTTMP=${PWD}

Source formatting simplifies filters without a repository or a revision resolver.

  $ josh-filter -p
  :/
  $ josh-filter -p ''
  :empty
  $ josh-filter -p '# Comment only'
  # Comment only
  :empty
  $ josh-filter --fmt
  :/
  $ josh-filter --fmt ''
  :empty
  $ josh-filter -p --fmt :/a 2>/dev/null
  [2]

  $ cat > workspace.josh <<'EOF'
  > # Keep the named baseline and fallback
  > # Literal {@target} in a comment
  > :$.={#baseline|#^2~3}:/src:/nested
  > EOF
  $ chmod +x workspace.josh
  $ josh-filter --fmt --file workspace.josh
  $ test -x workspace.josh
  $ cat workspace.josh
  # Keep the named baseline and fallback
  # Literal {@target} in a comment
  :$.={#baseline|#^2~3}:/src/nested
  $ cp workspace.josh expected
  $ touch -t 200501010000 workspace.josh
  $ cp -p workspace.josh timestamp
  $ josh-filter --fmt --file workspace.josh
  $ diff -u expected workspace.josh
  $ test ! workspace.josh -nt timestamp
  $ josh-filter -p "$(cat workspace.josh)" > formatted-argument
  $ diff -u workspace.josh formatted-argument
  $ josh-filter --fmt "$(cat workspace.josh)" > formatted-fmt-argument
  $ diff -u workspace.josh formatted-fmt-argument

Formatting through a symlink preserves the link and updates its target.

  $ printf 'mod/a=:/shared/a\n' > target.josh
  $ ln -s target.josh link.josh
  $ josh-filter --fmt --file link.josh
  $ test -L link.josh
  $ cat target.josh
  mod/a = :/shared/a

Invalid input must not be overwritten.

  $ printf ':invalid-filter\n' > invalid.josh
  $ cp invalid.josh expected
  $ josh-filter --fmt --file invalid.josh 2>/dev/null
  [1]
  $ diff -u expected invalid.josh

Output mode controls the outer compose independently of input source.

  $ printf ':[:/a,:/b]\n' > compose.josh
  $ josh-filter --fmt --file compose.josh
  $ cat compose.josh
  :/a
  :/b
  $ josh-filter --fmt ':[:/a,:/b]'
  :/a
  :/b
  $ cp compose.josh expected
  $ josh-filter -p --file compose.josh
  :[
      :/a
      :/b
  ]
  $ diff -u expected compose.josh
  $ josh-filter -p ':[:/a,:/b]'
  :[
      :/a
      :/b
  ]
  $ josh-filter -p ':[left=:$.={#first},right=:$.={#second}]'
  :[
      left = :$.={#first}
      right = :$.={#second}
  ]
  $ josh-filter --fmt ':[left=:$.={#first},right=:$.={#second}]'
  left = :$.={#first}
  right = :$.={#second}

Symbolic squash lowers to revision arms in last-wins order.

  $ cat > squash.josh <<'EOF'
  > :squash({@first}:/a:/b,{@second}:/c:/d)
  > EOF
  $ josh-filter --fmt --file squash.josh
  $ cat squash.josh
  :rev(=={@second}:/c/d,=={@first}:/a/b,_:SQUASH)
  $ cp squash.josh expected
  $ josh-filter --fmt --file squash.josh
  $ diff -u expected squash.josh
  $ josh-filter -p "$(cat squash.josh)" > formatted-squash-argument
  $ diff -u squash.josh formatted-squash-argument
  $ josh-filter -p ':rev(=={@target^2}:/src:/nested,_:/fallback)'
  :rev(=={@target^2}:/src/nested,_:/fallback)

Unreadable files must not silently format the default filter.

  $ josh-filter --fmt --file missing.josh
  ERROR: Failed to read filter file missing.josh
  [1]
  $ test ! -e missing.josh

  $ git init -q
  $ git commit -q --allow-empty -m "empty"

Transformation flags retain the compiled filter path.

  $ josh-filter -p --single :/a
  :SQUASH:/a
  $ josh-filter --fmt --single :/a
  :SQUASH:/a
  $ josh-filter --fmt --reverse ':[:/a,:/b]'
  :prefix=a
  :prefix=b
  $ josh-filter -p --reverse --file compose.josh
  :[
      :prefix=a
      :prefix=b
  ]
  $ josh-filter --fmt --reverse --file compose.josh
  $ cat compose.josh
  :prefix=a
  :prefix=b
  $ printf ':/a\n' > single.josh
  $ josh-filter --fmt --single --file single.josh
  $ cat single.josh
  :SQUASH:/a

  $ josh-filter -p :/a
  :/a
  $ josh-filter -p :/"a"
  :/a
  $ josh-filter --reverse -p :/a
  :prefix=a
  $ josh-filter -p :/a~
  :/a~
  $ josh-filter -p ':/"a%\"$"'
  :/"a%\"$"
  $ josh-filter -p :/a:/b
  :/a/b
  $ josh-filter -p :prefix=x/y:/x
  :prefix=y
  $ josh-filter -p :[:/a:/b,:/a/b]
  :/a/b
  $ josh-filter -p :[:empty,:/a]
  :/a
  $ josh-filter --reverse -p :[:empty,:/a]
  :prefix=a
  $ josh-filter -p :[x=:/a:/b:/d,y=:/a:/c:/d]
  :/a:[
      x = :/b/d
      y = :/c/d
  ]
  $ josh-filter --reverse -p :[x=:/a:/b:/d,y=:/a:/c:/d]
  a = :[
      b/d = :/x
      c/d = :/y
  ]
  $ josh-filter -p :exclude[:/a:/b]
  :exclude[:/a/b]
  $ josh-filter -p :exclude[:/a,:/b]
  :exclude[
      :/a
      :/b
  ]
  $ josh-filter --reverse -p :exclude[:/a,:/b]
  :exclude[
      :prefix=a
      :prefix=b
  ]
  $ josh-filter -p :exclude[::a/,::b/]
  :exclude[
      ::a/
      ::b/
  ]
  $ josh-filter --reverse -p :exclude[::a/,::b/]
  :exclude[
      ::a/
      ::b/
  ]
  $ josh-filter -p :[::a,::b]:/c
  :[
      ::a:/c
      ::b:/c
  ]
  $ josh-filter -p :[::a,::b]::c
  :[
      ::a
      ::b
  ]::c
Exclude of compose should not be split out
  $ josh-filter -p :[:/a:prefix=a,:/b:prefix=b]:exclude[::a/a,::b/b]
  :[
      ::a/
      ::b/
  ]:exclude[
      a = :/a::a
      b = :/b::b
  ]
  $ josh-filter --reverse -p :[:/a:prefix=a,:/b:prefix=b]:exclude[::a/a,::b/b]
  :exclude[
      a = :/a::a
      b = :/b::b
  ]:[
      ::a/
      ::b/
  ]
  $ josh-filter -p :prefix=a/b:prefix=c
  :prefix=c/a/b
  $ josh-filter --reverse -p :prefix=a/b:prefix=c
  :/c/a/b

  $ josh-filter -p :[:/a,:/b]:[:empty,:/]
  :[
      :/a
      :/b
  ]

  $ josh-filter -p :subtract[a=:[::x/,::y/,::z/],b=:[::x/,::y/]]
  a/z = :/z
  $ josh-filter -p :subtract[a=:[::x/,::y/,::z/],a=:[::x/,::y/]]
  a/z = :/z
  $ josh-filter -p :subtract[a=:[::x/,::y/],a=:[::x/,::y/]]
  :empty
  $ josh-filter --reverse -p :subtract[a=:[::x/,::y/],a=:[::x/,::y/]]
  :empty
  $ josh-filter -p :subtract[a=:[::x/,::y/],b=:[::x/,::y/]]
  :empty

  $ cat > f <<EOF
  > a/b = :/a/b
  > a/j = :/a/j
  > x/gg = :/a/x/gg
  > x/c++666 = :/a/x/c++666
  > x/g = :/a/x/g
  > p/au/bs/i1 = :/m/bs/m2/i/tc/i1
  > p/au/bs/i2 = :/m/bs/m2/i/tc/i2
  > x/u = :/a/x/u
  > p/au/bs/gt = :/m/bs/m2/i/tgt
  > x/d = :/a/x/d
  > EOF
  $ josh-filter --fmt --file f
  $ cat f
  :/a:[
      a = :[
          ::b/
          ::j/
      ]
      x = :/x:[
          ::c++666/
          ::d/
          ::g/
          ::gg/
          ::u/
      ]
  ]
  p/au/bs = :/m/bs/m2/i:[
      :/tc:[
          ::i1/
          ::i2/
      ]
      gt = :/tgt
  ]

  $ cat > f <<EOF
  > :subtract[:[
  >     ::a/
  >     ::b/
  > ],:[
  >     ::a/
  >     ::c/
  > ]]
  > EOF
  $ josh-filter --fmt --file f
  $ cat f
  b = :subtract[
      :/b
      :/c
  ]

  $ cat > f <<EOF
  > :subtract[
  >     :[
  >         :/a:[
  >             a = :[
  >                 ::b/
  >                 ::j/
  >             ]
  >             x = :/x:[
  >                 ::c++666/
  >                 ::d/
  >                 ::g/
  >                 ::gg/
  >                 ::u/
  >             ]
  >         ]
  >         p/au/bs = :/m/bs/m2/i:[
  >             :/tc:[
  >                 ::i1/
  >                 ::i2/
  >             ]
  >             gt = :/tgt
  >         ]
  >    ],:[
  >         :/a:[
  >             a = :[
  >                 ::b/
  >                 ::j/
  >             ]
  >             x = :/x:[
  >                 ::c++666/
  >                 ::d/
  >                 ::gg/
  >                 ::u/
  >             ]
  >         ]
  >         p/au/bs = :/m/bs/m2/i:[
  >             :/tc:[
  >                 ::i1/
  >                 ::i2/
  >             ]
  >             gt = :/tgt
  >         ]
  >    ]
  > ]
  > EOF

  $ josh-filter --fmt --file f
  $ cat f
  x/g = :/a/x/g

  $ cat > f <<EOF
  > :subtract[
  >     :[
  >         :/a:[
  >             a = :[
  >                 ::b/
  >                 ::j/
  >             ]
  >             x = :/x:[
  >                 ::c++666/
  >                 ::d/
  >                 ::g/
  >                 ::gg/
  >                 ::u/
  >             ]
  >         ]
  >         p/au/bs = :/m/bs/m2/i:[
  >             :/tc:[
  >                 ::i2/
  >             ]
  >             gt = :/tgt
  >         ]
  >    ],:[
  >         :/a:[
  >             a = :[
  >                 ::b/
  >                 ::j/
  >             ]
  >             x = :/x:[
  >                 ::c++666/
  >                 ::d/
  >                 ::gg/
  >                 ::u/
  >             ]
  >         ]
  >         p/au/bs = :/m/bs/m2/i:[
  >             :/tc:[
  >                 ::i1/
  >                 ::i2/
  >             ]
  >             gt = :/tgt
  >         ]
  >    ]
  > ]
  > EOF

  $ josh-filter --fmt --file f
  $ cat f
  x/g = :subtract[
      :/a/x/g
      :/m/bs/m2/i/tc/i1
  ]

  $ cat > f <<EOF
  > a/subsub1 = :/sub1/subsub1
  > a/subsub2 = :/sub1/subsub2
  > EOF

  $ josh-filter --fmt --file f
  $ cat f
  a = :/sub1:[
      ::subsub1/
      ::subsub2/
  ]

Subdir only filters should not reorder filters that share a prefix
  $ cat > f <<EOF
  > a/subsub1 = :/sub1/subsub1
  > :/x/subsub2
  > EOF

  $ josh-filter --fmt --file f
  $ cat f
  a/subsub1 = :/sub1/subsub1
  :/x/subsub2

  $ cat > f <<EOF
  > :/x/subsub2
  > a/subsub1 = :/sub1/subsub1
  > EOF

  $ josh-filter --fmt --file f
  $ cat f
  :/x/subsub2
  a/subsub1 = :/sub1/subsub1
