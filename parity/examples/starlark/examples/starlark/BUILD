load(":defs.bzl", "greeter", "hello_toolchain", "tree", "upcase")

toolchain_type(name = "toolchain_type")

hello_toolchain(name = "hello_impl", greeting = "Greetings,")

toolchain(
    name = "hello_toolchain",
    toolchain = ":hello_impl",
    toolchain_type = ":toolchain_type",
)

greeter(name = "greet", who = "Bazel")

upcase(name = "shout", src = "message.txt", out = "shout.txt")

filegroup(name = "leaf", srcs = ["message.txt"])

# `tree` applies names_aspect to its deps; the executable prints the sorted names visited.
tree(name = "visited", deps = [":leaf"])

genrule(
    name = "from_genrule",
    srcs = [":shout"],
    outs = ["from_genrule.txt"],
    cmd = "cp $< $@",
)
