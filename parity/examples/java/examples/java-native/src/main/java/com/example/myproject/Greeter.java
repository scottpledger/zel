package com.example.myproject;

import java.io.PrintStream;

/** A tiny greeter used by the parity harness. */
public class Greeter {
  static PrintStream out = System.out;

  public static String getGreeting(String thing) {
    return "Hello " + thing.trim();
  }

  public static void main(String... args) {
    String thing = args.length > 0 ? args[0] : "world";
    out.println(getGreeting(thing));
  }
}
