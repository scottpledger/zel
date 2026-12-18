load("@rules_java//java:java_binary.bzl", "java_binary")
load("@rules_java//java:java_library.bzl", "java_library")
load("@rules_java//java:java_test.bzl", "java_test")

java_library(
    name = "greeter-lib",
    srcs = ["src/main/java/com/example/myproject/Greeter.java"],
)

java_binary(
    name = "hello",
    main_class = "com.example.myproject.Greeter",
    runtime_deps = [":greeter-lib"],
)

java_test(
    name = "check",
    srcs = ["src/test/java/com/example/myproject/Check.java"],
    main_class = "com.example.myproject.Check",
    use_testrunner = False,
    deps = [":greeter-lib"],
)

java_test(
    name = "fail",
    srcs = ["src/test/java/com/example/myproject/Fail.java"],
    main_class = "com.example.myproject.Fail",
    use_testrunner = False,
)
