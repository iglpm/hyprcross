#include <string>
#include <vector>

extern "C" int native_answer() {
    std::vector<std::string> values = {"target", "SDK"};
    return values[0].size() + values[1].size();
}
