#include "examples/cpp/hello-lib.h"
#include <string>
using hello::HelloLib; using std::string;
int main(int argc, char **argv) {
  HelloLib lib("Hello");
  string thing = argc > 1 ? argv[1] : "world";
  lib.greet(thing);
  return 0;
}
